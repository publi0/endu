//! On-demand endpoint compatibility checks and their local cache.
//!
//! Checks use only the bundled synthetic clip, never a user recording, and
//! store safe outcome categories (never keys, bodies or URLs). Results are
//! private to this machine and are not part of preferences export/import.

use crate::i18n::t;
use crate::openrouter::Config;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::Cursor;
use std::path::{Path, PathBuf};
use std::sync::{LazyLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{ModelRef, Provider, options};

pub const CHECKS_FILE: &str = "provider_network.json";
const VERSION: u32 = 1;
const MAX_FILE_BYTES: u64 = 128 * 1024;

#[derive(Clone, Copy, Debug, Deserialize, Eq, Ord, PartialEq, PartialOrd, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum Transport {
    Batch,
    Streaming,
}

impl Transport {
    pub fn label(self) -> &'static str {
        match self {
            Self::Batch => t("Recorded"),
            Self::Streaming => t("Live"),
        }
    }
}

#[derive(Clone, Copy, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(rename_all = "snake_case")]
pub enum CheckOutcome {
    Ok,
    Blocked,
    Auth,
    Unavailable,
    Network,
}

impl CheckOutcome {
    pub fn usable(self) -> bool {
        self == Self::Ok
    }

    pub fn label(self) -> &'static str {
        match self {
            Self::Ok => t("OK"),
            Self::Blocked => t("Blocked by network or proxy"),
            Self::Auth => t("Key rejected"),
            Self::Unavailable => t("Endpoint or model unavailable"),
            Self::Network => t("Network error"),
        }
    }
}

/// Classify an ordinary HTTP answer from a recorded-audio probe.
pub(crate) fn outcome_from_http_status(status: u16) -> CheckOutcome {
    match status {
        200..=299 => CheckOutcome::Ok,
        401 => CheckOutcome::Auth,
        403 | 407 | 300..=399 => CheckOutcome::Blocked,
        408 | 429 | 500..=599 => CheckOutcome::Unavailable,
        400..=499 => CheckOutcome::Unavailable,
        _ => CheckOutcome::Unavailable,
    }
}

/// Classify a WebSocket handshake failure, where a non-101 status (including
/// a 2xx HTML interception page) proves the upgrade never reached the provider.
pub(crate) fn outcome_from_live_status(status: u16) -> CheckOutcome {
    if (101..=199).contains(&status) || (200..300).contains(&status) {
        CheckOutcome::Blocked
    } else {
        outcome_from_http_status(status)
    }
}

#[derive(Clone, Debug, Deserialize, Eq, PartialEq, Serialize)]
#[serde(deny_unknown_fields)]
pub struct EndpointCheck {
    pub provider: Provider,
    pub transport: Transport,
    pub model: String,
    pub outcome: CheckOutcome,
    pub latency_ms: u64,
    pub checked_at_ms: u64,
}

#[derive(Clone, Debug, Deserialize, PartialEq, Serialize)]
#[serde(default)]
pub struct NetworkChecks {
    pub version: u32,
    pub checks: Vec<EndpointCheck>,
}

impl Default for NetworkChecks {
    fn default() -> Self {
        Self {
            version: VERSION,
            checks: Vec::new(),
        }
    }
}

impl NetworkChecks {
    pub fn get(&self, provider: Provider, transport: Transport) -> Option<&EndpointCheck> {
        self.checks
            .iter()
            .find(|check| check.provider == provider && check.transport == transport)
    }

    pub fn outcome(&self, provider: Provider, transport: Transport) -> Option<CheckOutcome> {
        self.get(provider, transport).map(|check| check.outcome)
    }

    /// A failed check blocks the transport; an unknown/never-checked transport
    /// stays allowed so a stale or absent check never disables a working path.
    pub fn blocked(&self, provider: Provider, transport: Transport) -> bool {
        self.outcome(provider, transport)
            .is_some_and(|outcome| !outcome.usable())
    }

    #[cfg(test)]
    pub fn allows(&self, provider: Provider, transport: Transport) -> bool {
        !self.blocked(provider, transport)
    }

    pub fn insert(&mut self, check: EndpointCheck) {
        self.checks.retain(|existing| {
            !(existing.provider == check.provider && existing.transport == check.transport)
        });
        self.checks.push(check);
        self.checks.sort_by_key(|check| {
            (
                check.provider,
                check.transport,
                check.model.clone(),
                check.checked_at_ms,
            )
        });
        self.version = VERSION;
    }

    pub fn load_at(path: &Path) -> Self {
        match std::fs::metadata(path) {
            Ok(metadata) if metadata.len() <= MAX_FILE_BYTES => {}
            Ok(_) => {
                tracing::warn!(path = %path.display(), "network checks file is too large; ignoring it");
                return Self::default();
            }
            Err(_) => return Self::default(),
        }
        match std::fs::read(path)
            .ok()
            .and_then(|bytes| serde_json::from_slice::<Self>(&bytes).ok())
            .filter(|checks| checks.version == VERSION && checks.checks.len() <= 64)
        {
            Some(mut checks) => {
                // Normalize duplicates and ordering from disk without failing.
                let mut normalized = Self::default();
                for check in checks.checks.drain(..) {
                    normalized.insert(check);
                }
                normalized
            }
            None => Self::default(),
        }
    }

    pub fn save_at(&self, path: &Path) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        crate::app_paths::write_private_file_atomic(path, &bytes)
    }

    pub fn load_from_disk() -> Self {
        checks_path().map_or_else(|_| Self::default(), |path| Self::load_at(&path))
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = checks_path().map_err(|error| std::io::Error::other(format!("{error:#}")))?;
        self.save_at(&path)?;
        apply_runtime(self);
        Ok(())
    }

    /// Deterministic offline fixture for preview screenshots/tests. Every
    /// supported transport passes, so preview layouts stay stable.
    pub fn preview_fixture() -> Self {
        let mut checks = Self::default();
        for provider in Provider::ALL {
            for transport in supported_transports(provider) {
                let ms = match (provider, transport) {
                    (_, Transport::Batch) => 180,
                    (_, Transport::Streaming) => 120,
                };
                checks.insert(EndpointCheck {
                    provider,
                    transport,
                    model: representative_model(&Config::default(), provider, transport)
                        .unwrap_or_default(),
                    outcome: CheckOutcome::Ok,
                    latency_ms: ms,
                    checked_at_ms: 0,
                });
            }
        }
        checks
    }
}

fn checks_path() -> color_eyre::Result<PathBuf> {
    Ok(crate::app_paths::support_dir()?.join(CHECKS_FILE))
}

/// Transports a provider's catalog actually offers.
pub fn supported_transports(provider: Provider) -> Vec<Transport> {
    let mut transports = BTreeSet::new();
    for model in super::native_models()
        .iter()
        .filter(|m| m.provider == provider)
    {
        if model.capabilities.batch {
            transports.insert(Transport::Batch);
        }
        if model.capabilities.streaming {
            transports.insert(Transport::Streaming);
        }
    }
    if provider == Provider::OpenRouter {
        transports.insert(Transport::Batch);
    }
    transports.into_iter().collect()
}

/// Pick one representative model for a provider/transport check. Prefer a
/// configured model, then the first native one that can use that transport.
pub fn representative_model(
    config: &Config,
    provider: Provider,
    transport: Transport,
) -> Option<String> {
    let configured = config
        .transcription
        .models
        .iter()
        .map(|id| id.trim())
        .filter(|id| !id.is_empty())
        .find(|id| {
            let model = ModelRef::parse(id);
            if model.provider != provider {
                return false;
            }
            let caps = model.capabilities();
            match transport {
                Transport::Batch => caps.batch,
                Transport::Streaming => {
                    caps.streaming && model.can_stream_language(&options(config, id).language)
                }
            }
        });
    if let Some(id) = configured {
        return Some(ModelRef::parse(id).key());
    }
    if provider == Provider::OpenRouter {
        return Some("microsoft/mai-transcribe-2".into());
    }
    super::native_models()
        .iter()
        .find(|model| {
            model.provider == provider
                && match transport {
                    Transport::Batch => model.capabilities.batch,
                    Transport::Streaming => model.capabilities.streaming,
                }
        })
        .map(|model| {
            ModelRef {
                provider,
                model: model.id,
            }
            .key()
        })
}

fn fixture_samples() -> Option<Vec<f32>> {
    let bytes = include_bytes!("../../resources/vocabulary-probe.wav");
    let mut reader = hound::WavReader::new(Cursor::new(bytes)).ok()?;
    let spec = reader.spec();
    if spec.channels != 1
        || spec.sample_rate != 16_000
        || spec.sample_format != hound::SampleFormat::Int
        || spec.bits_per_sample != 16
    {
        return None;
    }
    let samples: Vec<f32> = reader
        .samples::<i16>()
        .map(|sample| sample.ok().map(|value| f32::from(value) / 32768.0))
        .collect::<Option<_>>()?;
    (!samples.is_empty()).then_some(samples)
}

fn now_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis() as u64
}

/// Run real endpoint checks for the selected providers, persist the results
/// and update the runtime snapshot. Blocking; call off the UI thread.
pub fn check_providers(config: &Config, providers: &[Provider]) -> Result<NetworkChecks, String> {
    if cfg!(test) {
        return Err("Network checks are disabled in unit tests.".into());
    }
    let samples =
        fixture_samples().ok_or_else(|| t("Could not load the bundled audio clip.").to_string())?;
    let timeout = config
        .attempt_timeout()
        .clamp(Duration::from_secs(3), Duration::from_secs(20));
    let mut checks = NetworkChecks::load_from_disk();
    for provider in Provider::ALL {
        if !providers.contains(&provider) {
            continue;
        }
        for transport in supported_transports(provider) {
            let Some(model) = representative_model(config, provider, transport) else {
                continue;
            };
            let started = Instant::now();
            let outcome = if provider == Provider::Microsoft
                && super::microsoft_endpoint(config, transport == Transport::Streaming).is_err()
            {
                CheckOutcome::Unavailable
            } else {
                match transport {
                    Transport::Batch => {
                        match super::batch::probe_recorded(config, &model, &samples, timeout) {
                            Ok(()) => CheckOutcome::Ok,
                            Err(outcome) => outcome,
                        }
                    }
                    Transport::Streaming => {
                        match super::streaming::transcribe_completed(
                            config,
                            &model,
                            &samples,
                            &crate::vocabulary::Snapshot::default(),
                            timeout,
                            None,
                        ) {
                            Ok(result) if !result.text.trim().is_empty() => CheckOutcome::Ok,
                            Ok(_) => CheckOutcome::Unavailable,
                            Err(error) => {
                                let live = error.downcast_ref::<super::streaming::LiveError>();
                                match live.and_then(|error| error.status) {
                                    Some(status) => outcome_from_live_status(status),
                                    None => live.map_or(CheckOutcome::Network, |error| {
                                        live_outcome(error.error_kind)
                                    }),
                                }
                            }
                        }
                    }
                }
            };
            checks.insert(EndpointCheck {
                provider,
                transport,
                model,
                outcome,
                latency_ms: started.elapsed().as_millis().min(u64::MAX as u128) as u64,
                checked_at_ms: now_ms(),
            });
        }
    }
    checks
        .save()
        .map_err(|error| format!("{}: {error}", t("Could not save network check results.")))?;
    Ok(checks)
}

fn live_outcome(kind: crate::openrouter::stats::ErrorKind) -> CheckOutcome {
    use crate::openrouter::stats::ErrorKind;
    match kind {
        ErrorKind::Auth => CheckOutcome::Auth,
        ErrorKind::Timeout | ErrorKind::Network => CheckOutcome::Network,
        ErrorKind::RateLimited | ErrorKind::Server => CheckOutcome::Unavailable,
        ErrorKind::Rejected | ErrorKind::InvalidResponse => CheckOutcome::Blocked,
    }
}

/// Whether a recorded clip should go over the model's WebSocket instead of
/// batch because the last check blocked batch while streaming passed.
pub fn use_streaming_for_recorded(config: &Config, id: &str, checks: &NetworkChecks) -> bool {
    if !config.transcription.corporate_network_retry {
        return false;
    }
    let model = ModelRef::parse(id);
    let caps = model.capabilities();
    let options = options(config, id);
    caps.batch
        && caps.streaming
        && options.streaming
        && checks.blocked(model.provider, Transport::Batch)
        && !checks.blocked(model.provider, Transport::Streaming)
}

/// Whether a live primary that failed should be retried via its available
/// streaming transport instead of being skipped for a batch fallback.
pub fn corporate_streaming_retry(config: &Config, id: &str, checks: &NetworkChecks) -> bool {
    if !config.transcription.corporate_network_retry {
        return false;
    }
    let model = ModelRef::parse(id);
    let caps = model.capabilities();
    let options = options(config, id);
    caps.streaming
        && options.streaming
        && (!caps.batch || checks.blocked(model.provider, Transport::Batch))
        && !checks.blocked(model.provider, Transport::Streaming)
}

/// Whether live capture should not be opened because streaming is blocked
/// while batch is available for this model.
pub fn skip_live(config: &Config, id: &str, checks: &NetworkChecks) -> bool {
    if !config.transcription.corporate_network_retry {
        return false;
    }
    let model = ModelRef::parse(id);
    let caps = model.capabilities();
    caps.batch
        && caps.streaming
        && checks.blocked(model.provider, Transport::Streaming)
        && !checks.blocked(model.provider, Transport::Batch)
}

static RUNTIME: LazyLock<RwLock<NetworkChecks>> =
    LazyLock::new(|| RwLock::new(NetworkChecks::default()));

pub fn apply_runtime(checks: &NetworkChecks) {
    *RUNTIME.write().unwrap_or_else(|error| error.into_inner()) = checks.clone();
}

#[cfg(test)]
thread_local! {
    static TEST_CHECKS: std::cell::RefCell<NetworkChecks> =
        const { std::cell::RefCell::new(NetworkChecks { version: VERSION, checks: Vec::new() }) };
}

pub fn active() -> NetworkChecks {
    #[cfg(test)]
    {
        TEST_CHECKS.with(|checks| checks.borrow().clone())
    }
    #[cfg(not(test))]
    {
        RUNTIME
            .read()
            .unwrap_or_else(|error| error.into_inner())
            .clone()
    }
}

#[cfg(test)]
pub fn with_test_checks<T>(checks: NetworkChecks, run: impl FnOnce() -> T) -> T {
    struct Restore(NetworkChecks);
    impl Drop for Restore {
        fn drop(&mut self) {
            TEST_CHECKS.with(|checks| *checks.borrow_mut() = self.0.clone());
        }
    }
    let previous = TEST_CHECKS.with(|slot| std::mem::replace(&mut *slot.borrow_mut(), checks));
    let _restore = Restore(previous);
    run()
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn bundled_probe_clip_is_a_usable_16khz_mono_sample() {
        let samples = fixture_samples().expect("bundled probe clip");
        assert!(samples.len() > 16_000);
        assert!(samples.iter().any(|sample| sample.abs() > 0.01));
    }

    #[test]
    fn http_and_live_statuses_classify_network_blocks_distinctly() {
        assert_eq!(outcome_from_http_status(200), CheckOutcome::Ok);
        assert_eq!(outcome_from_http_status(401), CheckOutcome::Auth);
        for status in [302, 403, 407] {
            assert_eq!(outcome_from_http_status(status), CheckOutcome::Blocked);
        }
        for status in [400, 404, 422, 429, 500, 503] {
            assert_eq!(outcome_from_http_status(status), CheckOutcome::Unavailable);
        }
        assert_eq!(outcome_from_live_status(200), CheckOutcome::Blocked);
        assert_eq!(outcome_from_live_status(302), CheckOutcome::Blocked);
        assert_eq!(outcome_from_live_status(403), CheckOutcome::Blocked);
        assert_eq!(outcome_from_live_status(401), CheckOutcome::Auth);
        assert_eq!(outcome_from_live_status(503), CheckOutcome::Unavailable);
    }

    #[test]
    fn live_primary_skips_capture_when_corporate_check_blocks_streaming() {
        let mut config = Config::default();
        config.transcription.models = vec!["deepgram::nova-3".into()];
        config.transcription.corporate_network_retry = true;
        assert_eq!(
            crate::providers::streaming::live_primary(&config),
            Some("deepgram::nova-3")
        );
        let mut checks = NetworkChecks::default();
        checks.insert(EndpointCheck {
            provider: Provider::Deepgram,
            transport: Transport::Streaming,
            model: "deepgram::nova-3".into(),
            outcome: CheckOutcome::Blocked,
            latency_ms: 9,
            checked_at_ms: 1,
        });
        with_test_checks(checks, || {
            assert_eq!(crate::providers::streaming::live_primary(&config), None);
            config.transcription.corporate_network_retry = false;
            assert_eq!(
                crate::providers::streaming::live_primary(&config),
                Some("deepgram::nova-3")
            );
        });
    }

    #[test]
    fn checks_round_trip_privately_and_deduplicate_by_provider_and_transport() {
        let folder = std::env::temp_dir().join(format!(
            "endu-network-checks-{}-{}",
            std::process::id(),
            now_ms()
        ));
        let path = folder.join(CHECKS_FILE);
        let mut checks = NetworkChecks::default();
        checks.insert(EndpointCheck {
            provider: Provider::OpenAi,
            transport: Transport::Batch,
            model: "openai::gpt-transcribe".into(),
            outcome: CheckOutcome::Blocked,
            latency_ms: 42,
            checked_at_ms: 1,
        });
        checks.insert(EndpointCheck {
            provider: Provider::OpenAi,
            transport: Transport::Streaming,
            model: "openai::gpt-live-transcribe".into(),
            outcome: CheckOutcome::Ok,
            latency_ms: 17,
            checked_at_ms: 2,
        });
        checks.save_at(&path).unwrap();
        let loaded = NetworkChecks::load_at(&path);
        assert_eq!(loaded, checks);
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt;
            let mode = std::fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600);
        }
        // A newer check replaces the old row rather than appending.
        checks.insert(EndpointCheck {
            provider: Provider::OpenAi,
            transport: Transport::Batch,
            model: "openai::gpt-transcribe".into(),
            outcome: CheckOutcome::Ok,
            latency_ms: 9,
            checked_at_ms: 3,
        });
        assert_eq!(checks.checks.len(), 2);
        assert!(checks.allows(Provider::OpenAi, Transport::Batch));
        assert!(checks.allows(Provider::Microsoft, Transport::Batch));
        assert!(!checks.blocked(Provider::OpenAi, Transport::Streaming));
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn representative_models_prefer_the_configured_chain_and_fallback_to_native_catalog() {
        let mut config = Config::default();
        config.transcription.models = vec![
            "deepgram::nova-2".into(),
            "microsoft::MAI-Transcribe-2.5".into(),
        ];
        config.transcription.language = "auto".into();
        assert_eq!(
            representative_model(&config, Provider::Deepgram, Transport::Batch).as_deref(),
            Some("deepgram::nova-2")
        );
        // Nova-2 with Auto cannot stream; use another native streaming model.
        assert_eq!(
            representative_model(&config, Provider::Deepgram, Transport::Streaming).as_deref(),
            Some("deepgram::nova-3")
        );
        assert_eq!(
            representative_model(&config, Provider::Microsoft, Transport::Batch).as_deref(),
            Some("microsoft::MAI-Transcribe-2.5")
        );
        assert_eq!(
            representative_model(&config, Provider::OpenRouter, Transport::Batch).as_deref(),
            Some("microsoft/mai-transcribe-2")
        );
        assert!(supported_transports(Provider::OpenRouter) == vec![Transport::Batch]);
        assert!(
            supported_transports(Provider::Microsoft)
                == vec![Transport::Batch, Transport::Streaming]
        );
    }

    #[test]
    fn corporate_transport_choices_respect_the_toggle_and_unknown_checks() {
        let mut config = Config::default();
        let id = "deepgram::nova-3";
        let mut checks = NetworkChecks::default();
        checks.insert(EndpointCheck {
            provider: Provider::Deepgram,
            transport: Transport::Batch,
            model: id.into(),
            outcome: CheckOutcome::Blocked,
            latency_ms: 10,
            checked_at_ms: 1,
        });
        checks.insert(EndpointCheck {
            provider: Provider::Deepgram,
            transport: Transport::Streaming,
            model: id.into(),
            outcome: CheckOutcome::Ok,
            latency_ms: 10,
            checked_at_ms: 1,
        });
        assert!(!use_streaming_for_recorded(&config, id, &checks));
        assert!(!corporate_streaming_retry(&config, id, &checks));
        config.transcription.corporate_network_retry = true;
        assert!(use_streaming_for_recorded(&config, id, &checks));
        assert!(corporate_streaming_retry(&config, id, &checks));
        assert!(!skip_live(&config, id, &checks));
        // Unknown results keep the normal path.
        assert!(!use_streaming_for_recorded(
            &config,
            "openai::gpt-transcribe",
            &NetworkChecks::default()
        ));
        // Streaming blocked + batch available skips live and uses batch.
        let mut checks = NetworkChecks::default();
        checks.insert(EndpointCheck {
            provider: Provider::Deepgram,
            transport: Transport::Streaming,
            model: id.into(),
            outcome: CheckOutcome::Blocked,
            latency_ms: 10,
            checked_at_ms: 1,
        });
        assert!(skip_live(&config, id, &checks));
        // Streaming-only models retry streaming even without a stored check.
        config.transcription.models = vec!["elevenlabs::scribe_v2_realtime".into()];
        assert!(!use_streaming_for_recorded(
            &config,
            "elevenlabs::scribe_v2_realtime",
            &NetworkChecks::default()
        ));
        assert!(corporate_streaming_retry(
            &config,
            "elevenlabs::scribe_v2_realtime",
            &NetworkChecks::default()
        ));
    }
}
