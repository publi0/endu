//! Local Azure resource coordinates. Credentials stay in the provider Keychain item.
use crate::i18n::t;
use crate::openrouter::Config;
use serde::{Deserialize, Serialize};
use url::Url;

#[derive(Clone, Debug, Default, Deserialize, PartialEq, Serialize)]
#[serde(default, deny_unknown_fields)]
pub struct MicrosoftConfig {
    pub endpoint: String,
    pub streaming_endpoint: String,
    pub deployment: String,
}

impl MicrosoftConfig {
    /// Speech uses the same resource and key as batch. Retain explicitly
    /// configured Foundry Realtime deployments for existing installations.
    pub fn uses_speech_streaming(&self) -> bool {
        self.deployment.is_empty()
    }

    /// Canonicalize either accepted Azure root for each field: recorded audio
    /// and shared Speech streaming use the cognitive-services host, while a
    /// Foundry Realtime deployment uses the services.ai host.
    pub fn normalize(&mut self) -> Result<(), String> {
        if !self.endpoint.is_empty() {
            self.endpoint = canonical_root(&self.endpoint, false)?;
        }
        if !self.streaming_endpoint.is_empty() {
            self.streaming_endpoint = canonical_root(&self.streaming_endpoint, true)?;
        }
        if self.deployment.len() > 128
            || !self
                .deployment
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || matches!(c, b'-' | b'_' | b'.'))
        {
            return Err(t(
                "Use the Azure deployment name (letters, numbers, hyphens, underscores or dots).",
            )
            .into());
        }
        Ok(())
    }

    pub fn validate(&self) -> Result<(), String> {
        self.clone().normalize()
    }
}

fn canonical_root(value: &str, streaming: bool) -> Result<String, String> {
    let (resource, _) = parse_resource_root(value)?;
    let suffix = if streaming {
        ".services.ai.azure.com"
    } else {
        ".cognitiveservices.azure.com"
    };
    Ok(format!("https://{resource}{suffix}"))
}

fn parse_resource_root(value: &str) -> Result<(String, bool), String> {
    let message = t(
        "Enter an HTTPS Azure resource root such as https://name.cognitiveservices.azure.com or https://name.services.ai.azure.com in Providers.",
    )
    .to_owned();
    // Reject URL normalization tricks before parsing, and require one Azure resource label.
    if value.len() > 512 || value.contains('\\') || value.chars().any(char::is_whitespace) {
        return Err(message);
    }
    let parsed = Url::parse(value).map_err(|_| message.clone())?;
    let host = parsed.host_str().ok_or_else(|| message.clone())?;
    let (resource, services_ai) =
        if let Some(resource) = host.strip_suffix(".cognitiveservices.azure.com") {
            (resource, false)
        } else if let Some(resource) = host.strip_suffix(".services.ai.azure.com") {
            (resource, true)
        } else {
            return Err(message);
        };
    if parsed.scheme() != "https"
        || !parsed.username().is_empty()
        || parsed.password().is_some()
        || parsed.port().is_some()
        || parsed.query().is_some()
        || parsed.fragment().is_some()
        || parsed.path() != "/"
        || !(!resource.is_empty()
            && resource.len() <= 63
            && !resource.starts_with('-')
            && !resource.ends_with('-')
            && resource
                .bytes()
                .all(|c| c.is_ascii_alphanumeric() || c == b'-'))
    {
        return Err(message);
    }
    Ok((resource.to_owned(), services_ai))
}

fn resource_root(value: &str, streaming: bool) -> Result<Url, String> {
    let canonical = canonical_root(value, streaming)?;
    Url::parse(&canonical).map_err(|_| t("The Azure resource endpoint is invalid.").to_owned())
}

/// Generates a 32-hex-char RFC 4122 v4 request identifier for Azure Speech.
pub(crate) fn speech_request_id() -> String {
    let mut bytes = [0u8; 16];
    let filled = std::fs::File::open("/dev/urandom")
        .and_then(|mut file| std::io::Read::read_exact(&mut file, &mut bytes))
        .is_ok();
    if !filled {
        use std::hash::{BuildHasher, Hasher};
        let high = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        let low = std::collections::hash_map::RandomState::new()
            .build_hasher()
            .finish();
        bytes[..8].copy_from_slice(&high.to_le_bytes());
        bytes[8..].copy_from_slice(&low.to_le_bytes());
    }
    bytes[6] = (bytes[6] & 0x0f) | 0x40;
    bytes[8] = (bytes[8] & 0x3f) | 0x80;
    let mut id = String::with_capacity(32);
    for byte in bytes {
        use std::fmt::Write;
        let _ = write!(&mut id, "{byte:02x}");
    }
    id
}

/// Speech custom-domain WebSockets answer a valid key with a redirect to
/// `{region}.stt.speech.microsoft.com`. Endu never forwards a key across a
/// redirect, so it exchanges the key for a short-lived token on the configured
/// resource and connects to the fixed regional host with that token.
#[derive(Clone)]
pub(crate) struct SpeechSession {
    pub url: Url,
    pub token: String,
}

#[derive(Clone, Copy, Debug)]
pub(crate) struct SpeechSessionError {
    pub message: &'static str,
    pub auth: bool,
}

impl SpeechSessionError {
    const fn network(message: &'static str) -> Self {
        Self {
            message,
            auth: false,
        }
    }

    const fn auth(message: &'static str) -> Self {
        Self {
            message,
            auth: true,
        }
    }
}

/// Tokens last ten minutes; reuse one for eight so a dictation never starts
/// with a token about to expire.
const SPEECH_TOKEN_REUSE: std::time::Duration = std::time::Duration::from_secs(8 * 60);

struct CachedSpeechToken {
    endpoint: String,
    key_fingerprint: u64,
    issued: std::time::Instant,
    region: String,
    token: String,
}

static SPEECH_TOKEN: std::sync::Mutex<Option<CachedSpeechToken>> = std::sync::Mutex::new(None);

fn key_fingerprint(key: &str) -> u64 {
    use std::hash::{Hash, Hasher};
    let mut hasher = std::collections::hash_map::DefaultHasher::new();
    key.hash(&mut hasher);
    hasher.finish()
}

/// The regional Speech WebSocket for `custom_domain_url`, keeping its query
/// (format and language). The host is built from a validated region name only.
pub(crate) fn regional_speech_url(custom_domain_url: &Url, region: &str) -> Option<Url> {
    if !(2..=40).contains(&region.len())
        || !region
            .bytes()
            .all(|byte| byte.is_ascii_lowercase() || byte.is_ascii_digit())
    {
        return None;
    }
    let mut url = Url::parse(&format!(
        "wss://{region}.stt.speech.microsoft.com/speech/universal/v2"
    ))
    .ok()?;
    url.set_query(custom_domain_url.query());
    if let Some(domain) = custom_domain_url.host_str() {
        url.query_pairs_mut()
            .append_pair("Ocp-Apim-Custom-Domain-Name", domain);
    }
    Some(url)
}

/// The `region` claim of a Speech STS token. Only the payload is read; the
/// token itself is opaque to Endu and is never logged.
pub(crate) fn token_region(token: &str) -> Option<String> {
    let payload = token.split('.').nth(1)?;
    let bytes = base64url_decode(payload)?;
    let claims: serde_json::Value = serde_json::from_slice(&bytes).ok()?;
    claims.get("region")?.as_str().map(str::to_ascii_lowercase)
}

fn base64url_decode(text: &str) -> Option<Vec<u8>> {
    let mut bits = 0u32;
    let mut count = 0;
    let mut out = Vec::with_capacity(text.len() * 3 / 4);
    for byte in text.bytes() {
        let value = match byte {
            b'A'..=b'Z' => byte - b'A',
            b'a'..=b'z' => byte - b'a' + 26,
            b'0'..=b'9' => byte - b'0' + 52,
            b'-' | b'+' => 62,
            b'_' | b'/' => 63,
            b'=' => break,
            _ => return None,
        };
        bits = (bits << 6) | u32::from(value);
        count += 6;
        if count >= 8 {
            count -= 8;
            out.push((bits >> count) as u8);
        }
    }
    Some(out)
}

/// Exchanges the key on the configured resource (HTTPS, no redirects) and
/// returns the regional URL plus bearer token. Blocking: call off capture.
pub(crate) fn speech_session(
    config: &Config,
    custom_domain_url: &Url,
    key: &str,
    timeout: std::time::Duration,
) -> Result<SpeechSession, SpeechSessionError> {
    let mut sts = microsoft_endpoint(config, false).map_err(|_| {
        SpeechSessionError::network("Configure the Microsoft resource endpoint in Providers.")
    })?;
    sts.set_path("/sts/v1.0/issueToken");
    let endpoint = sts.to_string();
    let fingerprint = key_fingerprint(key);
    {
        let cached = SPEECH_TOKEN
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(cached) = cached.as_ref()
            && cached.endpoint == endpoint
            && cached.key_fingerprint == fingerprint
            && cached.issued.elapsed() < SPEECH_TOKEN_REUSE
        {
            return regional_speech_url(custom_domain_url, &cached.region)
                .map(|url| SpeechSession {
                    url,
                    token: cached.token.clone(),
                })
                .ok_or_else(|| {
                    SpeechSessionError::network("Microsoft returned an invalid Speech region.")
                });
        }
    }
    let agent = ureq::Agent::new_with_config(
        super::http_pool::configure_agent(
            ureq::Agent::config_builder()
                .http_status_as_error(false)
                .max_redirects(0)
                .https_only(true)
                .timeout_global(Some(timeout)),
        )
        .build(),
    );
    let mut response = agent
        .post(&endpoint)
        .header("Ocp-Apim-Subscription-Key", key)
        .header("Content-Type", "application/x-www-form-urlencoded")
        .send_empty()
        .map_err(|_| {
            SpeechSessionError::network(
                "Could not reach the Microsoft resource for a Speech token.",
            )
        })?;
    match response.status().as_u16() {
        200 => {}
        401 | 403 => {
            return Err(SpeechSessionError::auth(
                "Microsoft rejected the key for Speech.",
            ));
        }
        _ => {
            return Err(SpeechSessionError::network(
                "Microsoft could not issue a Speech token.",
            ));
        }
    }
    let token = response
        .body_mut()
        .with_config()
        .limit(16 * 1024)
        .read_to_string()
        .map_err(|_| SpeechSessionError::network("Microsoft returned an invalid Speech token."))?
        .trim()
        .to_owned();
    let region = token_region(&token).ok_or_else(|| {
        SpeechSessionError::network("Microsoft returned an invalid Speech token.")
    })?;
    let url = regional_speech_url(custom_domain_url, &region).ok_or_else(|| {
        SpeechSessionError::network("Microsoft returned an invalid Speech region.")
    })?;
    *SPEECH_TOKEN
        .lock()
        .unwrap_or_else(|error| error.into_inner()) = Some(CachedSpeechToken {
        endpoint,
        key_fingerprint: fingerprint,
        issued: std::time::Instant::now(),
        region,
        token: token.clone(),
    });
    Ok(SpeechSession { url, token })
}

/// Return only a validated root; adapters append their documented protocol paths.
pub fn microsoft_endpoint(config: &Config, streaming: bool) -> Result<Url, String> {
    config.microsoft.validate()?;
    let realtime = streaming && !config.microsoft.uses_speech_streaming();
    resource_root(
        if realtime {
            &config.microsoft.streaming_endpoint
        } else {
            &config.microsoft.endpoint
        },
        realtime,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn speech_request_ids_are_distinct_32_char_hex_v4_uuids() {
        let first = speech_request_id();
        let second = speech_request_id();
        assert_ne!(first, second);
        for id in [first, second] {
            assert_eq!(id.len(), 32);
            assert!(
                id.bytes()
                    .all(|b| b.is_ascii_hexdigit() && !b.is_ascii_uppercase())
            );
            assert_eq!(id.as_bytes()[12], b'4');
            assert!(matches!(id.as_bytes()[16], b'8' | b'9' | b'a' | b'b'));
        }
    }

    #[test]
    fn speech_sessions_use_the_token_region_on_the_fixed_microsoft_host() {
        // {"region":"southeastasia"} as a synthetic, unsigned JWT payload.
        let token = "e30.eyJyZWdpb24iOiJzb3V0aGVhc3Rhc2lhIn0.sig";
        assert_eq!(token_region(token).as_deref(), Some("southeastasia"));
        assert_eq!(token_region("not-a-token"), None);
        let custom = Url::parse(
            "wss://fixture.cognitiveservices.azure.com/stt/speech/universal/v2?format=simple&language=pt-BR",
        )
        .unwrap();
        let regional = regional_speech_url(&custom, "southeastasia").unwrap();
        assert_eq!(
            regional.as_str(),
            "wss://southeastasia.stt.speech.microsoft.com/speech/universal/v2?format=simple&language=pt-BR&Ocp-Apim-Custom-Domain-Name=fixture.cognitiveservices.azure.com"
        );
        // A region can never steer the connection to another host.
        for hostile in [
            "evil.com/",
            "a.b",
            "x@y",
            "",
            "UPPER",
            "east us",
            &"a".repeat(41),
        ] {
            assert!(regional_speech_url(&custom, hostile).is_none(), "{hostile}");
        }
    }

    #[test]
    fn azure_roots_reject_credentials_and_lookalike_hosts() {
        for bad in [
            "https://resource.cognitiveservices.azure.com.evil.test",
            "https://cognitiveservices.azure.com",
            "https://a.b.cognitiveservices.azure.com",
            "https://user:secret@resource.cognitiveservices.azure.com",
            "http://resource.cognitiveservices.azure.com",
            "https://resource.cognitiveservices.azure.com:444",
            "https://resource.cognitiveservices.azure.com/path",
            "https://resource.cognitiveservices.azure.com?key=secret",
            "https://resource.cognitiveservices.azure.com#fragment",
            "https://resource.cognitiveservices.azure.com\\@evil.test",
            "https:// resource.cognitiveservices.azure.com",
            "https://-resource.cognitiveservices.azure.com",
        ] {
            let error = resource_root(bad, false).unwrap_err();
            assert!(!error.contains("secret"));
        }
        assert!(resource_root("https://fixture.cognitiveservices.azure.com/", false).is_ok());
        assert!(resource_root("https://fixture.services.ai.azure.com", true).is_ok());
        assert_eq!(
            resource_root("https://fixture.services.ai.azure.com", false)
                .unwrap()
                .host_str(),
            Some("fixture.cognitiveservices.azure.com"),
            "pasting a Foundry root in the resource field uses its batch/Speech host"
        );
        assert_eq!(
            resource_root("https://fixture.cognitiveservices.azure.com", true)
                .unwrap()
                .host_str(),
            Some("fixture.services.ai.azure.com")
        );
        assert!(resource_root("https://fixture.services.ai.azure.com.evil.test", false).is_err());
    }

    #[test]
    fn microsoft_config_normalizes_services_roots_when_saving() {
        let mut config = MicrosoftConfig {
            endpoint: "https://mai-publio-centralus.services.ai.azure.com".into(),
            streaming_endpoint: "https://mai-publio-centralus.cognitiveservices.azure.com".into(),
            deployment: "MAI-Transcribe-2-Streaming".into(),
        };
        config.normalize().unwrap();
        assert_eq!(
            config.endpoint,
            "https://mai-publio-centralus.cognitiveservices.azure.com"
        );
        assert_eq!(
            config.streaming_endpoint,
            "https://mai-publio-centralus.services.ai.azure.com"
        );
        config.endpoint = "https://mai-publio-centralus.services.ai.azure.com.evil.test".into();
        assert!(config.normalize().is_err());
    }

    #[test]
    fn empty_connections_migrate_but_cannot_transcribe() {
        let old: Config = serde_json::from_str("{}").unwrap();
        assert_eq!(old.microsoft, MicrosoftConfig::default());
        assert!(old.microsoft.validate().is_ok());
        assert!(microsoft_endpoint(&old, false).is_err());
        assert!(microsoft_endpoint(&old, true).is_err());
        let mut config = old;
        config.microsoft.endpoint = "https://fixture.services.ai.azure.com".into();
        assert_eq!(
            microsoft_endpoint(&config, false).unwrap().host_str(),
            Some("fixture.cognitiveservices.azure.com"),
            "a pasted services.ai root still resolves the batch/Speech endpoint"
        );
        config.microsoft.endpoint = "https://fixture.cognitiveservices.azure.com".into();
        assert!(microsoft_endpoint(&config, false).is_ok());
        config.microsoft.streaming_endpoint = "https://fixture.services.ai.azure.com".into();
        assert_eq!(
            microsoft_endpoint(&config, true).unwrap(),
            microsoft_endpoint(&config, false).unwrap()
        );
        config.microsoft.deployment = "MAI-Transcribe-2-Streaming".into();
        assert!(microsoft_endpoint(&config, true).is_ok());
        config.microsoft.deployment = "injected\nname".into();
        assert!(config.microsoft.validate().is_err());
    }
}
