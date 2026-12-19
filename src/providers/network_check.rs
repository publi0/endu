//! On-demand endpoint compatibility checks and their local cache.
//!
//! Checks use only the bundled synthetic clip (with neutral model options, no
//! user prompt or vocabulary), never a user recording, and store safe outcome
//! categories (never keys, bodies or URLs). Results are private to this
//! machine, stay until the user checks again or the endpoint configuration
//! changes, and are not part of preferences export/import.

use crate::i18n::t;
use crate::openrouter::Config;
use serde::{Deserialize, Serialize};
use std::collections::BTreeSet;
use std::io::{Cursor, Read};
use std::path::{Path, PathBuf};
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{LazyLock, RwLock};
use std::time::{Duration, Instant, SystemTime, UNIX_EPOCH};

use super::{ModelRef, Provider, options};

pub const CHECKS_FILE: &str = "provider_network.json";
const VERSION: u32 = 2;
const MAX_FILE_BYTES: u64 = 128 * 1024;
const MAX_CHECKS: usize = 64;
/// Bound one on-demand run across all configured providers.
const TOTAL_CHECK_BUDGET: Duration = Duration::from_secs(60);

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
    Empty,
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
            Self::Empty => t("No transcription text returned"),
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

pub(crate) fn live_outcome(kind: crate::openrouter::stats::ErrorKind) -> CheckOutcome {
    use crate::openrouter::stats::ErrorKind;
    match kind {
        ErrorKind::Auth => CheckOutcome::Auth,
        ErrorKind::Timeout | ErrorKind::Network => CheckOutcome::Network,
        ErrorKind::RateLimited | ErrorKind::Server => CheckOutcome::Unavailable,
        ErrorKind::Rejected | ErrorKind::InvalidResponse => CheckOutcome::Unavailable,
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
#[serde(deny_unknown_fields)]
pub struct NetworkChecks {
    pub version: u32,
    #[serde(default)]
    pub context: String,
    #[serde(default)]
    pub checks: Vec<EndpointCheck>,
}

impl Default for NetworkChecks {
    fn default() -> Self {
        Self::with_context(String::new())
    }
}

impl NetworkChecks {
    fn with_context(context: String) -> Self {
        Self {
            version: VERSION,
            context,
            checks: Vec::new(),
        }
    }

    #[cfg(test)]
    pub fn is_empty(&self) -> bool {
        self.checks.is_empty()
    }

    pub fn get(&self, provider: Provider, transport: Transport) -> Option<&EndpointCheck> {
        self.checks
            .iter()
            .find(|check| check.provider == provider && check.transport == transport)
    }

    pub fn outcome(&self, provider: Provider, transport: Transport) -> Option<CheckOutcome> {
        self.get(provider, transport).map(|check| check.outcome)
    }

    /// Only a network/proxy block steers transport selection. Auth errors,
    /// transient outages and missing checks stay visible in Providers but
    /// never disable the normal path indefinitely.
    pub fn blocked(&self, provider: Provider, transport: Transport) -> bool {
        self.outcome(provider, transport) == Some(CheckOutcome::Blocked)
    }

    /// Any stored non-OK result (for failure badges/notices), including
    /// blocked, auth, unavailable and network errors.
    pub fn failed(&self, provider: Provider, transport: Transport) -> bool {
        self.outcome(provider, transport)
            .is_some_and(|outcome| !outcome.usable())
    }

    pub fn insert(&mut self, check: EndpointCheck) {
        if let Some(existing) = self.checks.iter().find(|existing| {
            existing.provider == check.provider && existing.transport == check.transport
        }) && existing.checked_at_ms > check.checked_at_ms
        {
            return;
        }
        self.checks.retain(|existing| {
            !(existing.provider == check.provider && existing.transport == check.transport)
        });
        self.checks.push(check);
        self.checks.sort_by(|left, right| {
            (left.provider, left.transport, left.checked_at_ms).cmp(&(
                right.provider,
                right.transport,
                right.checked_at_ms,
            ))
        });
        self.version = VERSION;
    }

    pub fn remove_provider(&mut self, provider: Provider) {
        self.checks.retain(|check| check.provider != provider);
    }

    pub fn load_at(path: &Path) -> Self {
        let Ok(mut file) = std::fs::File::open(path) else {
            return Self::default();
        };
        let Ok(metadata) = file.metadata() else {
            return Self::default();
        };
        if !metadata.is_file() || metadata.len() > MAX_FILE_BYTES {
            tracing::warn!(path = %path.display(), "network checks file is not a bounded regular file; ignoring it");
            return Self::default();
        }
        let mut bytes = Vec::new();
        if file
            .by_ref()
            .take(MAX_FILE_BYTES + 1)
            .read_to_end(&mut bytes)
            .is_err()
            || bytes.len() as u64 > MAX_FILE_BYTES
        {
            return Self::default();
        }
        let Ok(mut checks) = serde_json::from_slice::<Self>(&bytes) else {
            return Self::default();
        };
        if checks.version != VERSION
            || checks.checks.len() > MAX_CHECKS
            || !checks.checks.iter().all(valid_check)
        {
            return Self::default();
        }
        let mut normalized = Self::with_context(checks.context);
        for check in checks.checks.drain(..) {
            normalized.insert(check);
        }
        normalized
    }

    pub fn save_at(&self, path: &Path) -> std::io::Result<()> {
        let bytes = serde_json::to_vec_pretty(self)
            .map_err(|error| std::io::Error::other(error.to_string()))?;
        crate::app_paths::write_private_file_atomic(path, &bytes)
    }

    pub fn load_from_disk() -> Self {
        checks_path().map_or_else(|_| Self::default(), |path| Self::load_at(&path))
    }

    fn scoped_to_config(self, config: &Config) -> Self {
        let context = context_fingerprint(config);
        if self.context == context {
            self
        } else {
            Self::with_context(context)
        }
    }

    pub fn load_for_config(config: &Config) -> Self {
        Self::load_from_disk().scoped_to_config(config)
    }

    pub fn save(&self) -> std::io::Result<()> {
        let path = checks_path().map_err(|error| std::io::Error::other(format!("{error:#}")))?;
        self.save_at(&path)?;
        apply_runtime(self);
        INITIALIZED.store(true, Ordering::Release);
        Ok(())
    }

    /// Offline fixture for preview screenshots/tests.
    pub fn preview_fixture() -> Self {
        let mut checks = Self::with_context(context_fingerprint(&Config::default()));
        let stamp = now_ms();
        for provider in Provider::ALL {
            for transport in supported_transports(provider) {
                let ms = match transport {
                    Transport::Batch => 180,
                    Transport::Streaming => 120,
                };
                checks.insert(EndpointCheck {
                    provider,
                    transport,
                    model: representative_model(&Config::default(), provider, transport)
                        .unwrap_or_default(),
                    outcome: CheckOutcome::Ok,
                    latency_ms: ms,
                    checked_at_ms: stamp,
                });
            }
        }
        checks
    }
}

fn valid_check(check: &EndpointCheck) -> bool {
    check.model.len() <= 200
        && !check.model.chars().any(char::is_control)
        && check.latency_ms <= 10 * 60 * 1_000
}

/// Fingerprint of the endpoint configuration only (never credentials), so a
/// check made against an old endpoint never steers a newly configured one.
fn context_fingerprint(config: &Config) -> String {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for part in [
        config.base_url.as_str(),
        config.microsoft.endpoint.as_str(),
        config.microsoft.streaming_endpoint.as_str(),
        config.microsoft.deployment.as_str(),
    ] {
        for byte in part.bytes() {
            hash ^= u64::from(byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
        hash ^= 0xff;
        hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
    }
    format!("{hash:016x}")
}

/// Neutral model options for a probe: never send the user's saved context or
/// sampling options, while keeping the configured language for validation.
pub(crate) fn probe_config(config: &Config, model_id: &str) -> Config {
    let mut probe = config.clone();
    let key = ModelRef::parse(model_id).key();
    let mut neutral = options(config, model_id);
    neutral.prompt.clear();
    neutral.temperature = None;
    probe.transcription.model_options.insert(key, neutral);
    probe.transcription.temperature = None;
    probe
}

fn checks_path() -> color_eyre::Result<PathBuf> {
    Ok(crate::app_paths::support_dir()?.join(CHECKS_FILE))
}

/// Transports a provider's catalog actually offers.
pub fn supported_transports(provider: Provider) -> Vec<Transport> {
    let mut transports = BTreeSet::new();
    for model in super::native_models()
        .iter()
        .filter(|model| model.provider == provider)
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
        .filter(|model| model.provider == provider)
        .find(|model| {
            let key = ModelRef {
                provider,
                model: model.id,
            }
            .key();
            match transport {
                Transport::Batch => model.capabilities.batch,
                Transport::Streaming => {
                    model.capabilities.streaming
                        && ModelRef {
                            provider,
                            model: model.id,
                        }
                        .can_stream_language(&options(config, &key).language)
                }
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

/// Ordered list of providers/transports to probe for one run.
fn provider_targets(config: &Config, providers: &[Provider]) -> Vec<(Provider, Transport, String)> {
    let mut targets = Vec::new();
    for provider in Provider::ALL {
        if !providers.contains(&provider) {
            continue;
        }
        for transport in supported_transports(provider) {
            if let Some(model) = representative_model(config, provider, transport) {
                targets.push((provider, transport, model));
            }
        }
    }
    targets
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
    let speech: Vec<f32> = reader
        .samples::<i16>()
        .map(|sample| sample.ok().map(|value| f32::from(value) / 32768.0))
        .collect::<Option<_>>()?;
    if speech.is_empty() {
        return None;
    }
    // Some streaming providers (notably Deepgram with endpointing disabled)
    // discard speech that starts at sample zero; pad both ends with 250 ms of
    // silence so probes test the endpoint instead of the fixture's edge.
    const PAD: usize = 4_000;
    let mut samples = Vec::with_capacity(speech.len() + PAD * 2);
    samples.resize(PAD, 0.0);
    samples.extend(speech);
    samples.resize(samples.len() + PAD, 0.0);
    Some(samples)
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
        .clamp(Duration::from_secs(3), Duration::from_secs(12));
    let mut checks = NetworkChecks::with_context(context_fingerprint(config));
    let started_all = Instant::now();
    for (provider, transport, model) in provider_targets(config, providers) {
        if started_all.elapsed() >= TOTAL_CHECK_BUDGET {
            break;
        }
        let probe = probe_config(config, &model);
        let started = Instant::now();
        let outcome = if provider == Provider::Microsoft
            && super::microsoft_endpoint(config, transport == Transport::Streaming).is_err()
        {
            CheckOutcome::Unavailable
        } else {
            match transport {
                Transport::Batch => {
                    match super::batch::probe_recorded(&probe, &model, &samples, timeout) {
                        Ok(()) => CheckOutcome::Ok,
                        Err(outcome) => outcome,
                    }
                }
                Transport::Streaming => streaming_probe_outcome(super::streaming::probe_completed(
                    &probe,
                    &model,
                    &samples,
                    &crate::vocabulary::Snapshot::default(),
                    timeout,
                )),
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
    checks
        .save()
        .map_err(|error| format!("{}: {error}", t("Could not save network check results.")))?;
    Ok(checks)
}

fn streaming_probe_outcome(
    result: color_eyre::Result<super::streaming::LiveResult>,
) -> CheckOutcome {
    match result {
        Ok(result) if !result.text.trim().is_empty() => CheckOutcome::Ok,
        Ok(_) => CheckOutcome::Empty,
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
        && model.can_stream_language(&options.language)
        && checks.blocked(model.provider, Transport::Batch)
        && !checks.failed(model.provider, Transport::Streaming)
}

/// Whether a model whose live transport failed should be retried via its
/// available streaming transport instead of being skipped for a fallback.
/// Requires an explicit fresh check result; unknown checks keep normal behavior.
pub fn corporate_streaming_retry(config: &Config, id: &str, checks: &NetworkChecks) -> bool {
    if !config.transcription.corporate_network_retry {
        return false;
    }
    let model = ModelRef::parse(id);
    let caps = model.capabilities();
    let options = options(config, id);
    if !caps.streaming
        || !options.streaming
        || !model.can_stream_language(&options.language)
        || checks.failed(model.provider, Transport::Streaming)
    {
        return false;
    }
    if caps.batch {
        checks.blocked(model.provider, Transport::Batch)
    } else {
        checks.outcome(model.provider, Transport::Streaming) == Some(CheckOutcome::Ok)
    }
}

/// Whether live capture should not be opened because streaming is blocked in
/// the last check. Recorded audio or a fallback remains available.
pub fn skip_live(config: &Config, id: &str, checks: &NetworkChecks) -> bool {
    if !config.transcription.corporate_network_retry {
        return false;
    }
    let model = ModelRef::parse(id);
    let caps = model.capabilities();
    let options = options(config, id);
    caps.streaming
        && options.streaming
        && model.can_stream_language(&options.language)
        && checks.blocked(model.provider, Transport::Streaming)
}

static RUNTIME: LazyLock<RwLock<NetworkChecks>> =
    LazyLock::new(|| RwLock::new(NetworkChecks::default()));
static INITIALIZED: AtomicBool = AtomicBool::new(false);

pub fn apply_runtime(checks: &NetworkChecks) {
    *RUNTIME.write().unwrap_or_else(|error| error.into_inner()) = checks.clone();
}

/// Load checks from disk once, then only clear the runtime snapshot when the
/// endpoint configuration changes. Avoids file I/O on every config read.
#[cfg_attr(test, allow(dead_code))]
pub fn sync_runtime_for_config(config: &Config) {
    let context = context_fingerprint(config);
    if !INITIALIZED.load(Ordering::Acquire) {
        let checks = NetworkChecks::load_for_config(config);
        apply_runtime(&checks);
        INITIALIZED.store(true, Ordering::Release);
        return;
    }
    let stale = {
        let current = RUNTIME.read().unwrap_or_else(|error| error.into_inner());
        current.context != context
    };
    if stale {
        apply_runtime(&NetworkChecks::with_context(context));
    }
}

/// Initialize the runtime snapshot from disk for an explicit config load.
pub fn initialize_runtime_for_config(config: &Config) -> NetworkChecks {
    let checks = NetworkChecks::load_for_config(config);
    apply_runtime(&checks);
    INITIALIZED.store(true, Ordering::Release);
    checks
}

#[cfg(test)]
thread_local! {
    static TEST_CHECKS: std::cell::RefCell<NetworkChecks> =
        const { std::cell::RefCell::new(NetworkChecks { version: VERSION, context: String::new(), checks: Vec::new() }) };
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

    fn check(provider: Provider, transport: Transport, outcome: CheckOutcome) -> EndpointCheck {
        EndpointCheck {
            provider,
            transport,
            model: "fixture".into(),
            outcome,
            latency_ms: 12,
            checked_at_ms: now_ms(),
        }
    }

    #[test]
    fn streaming_probe_maps_empty_text_separately_and_classifies_errors() {
        let live = |text: &str| {
            Ok(super::super::streaming::LiveResult {
                text: text.into(),
                model: "deepgram::nova-3".into(),
                keyword_count: 0,
                latency_ms: 10,
            })
        };
        assert_eq!(streaming_probe_outcome(live("ok")), CheckOutcome::Ok);
        assert_eq!(streaming_probe_outcome(live("  \n")), CheckOutcome::Empty);
        assert_eq!(
            streaming_probe_outcome(Err(super::super::streaming::fixture_error(
                Some(401),
                false
            ))),
            CheckOutcome::Auth
        );
        assert_eq!(
            streaming_probe_outcome(Err(super::super::streaming::fixture_error(
                Some(403),
                false
            ))),
            CheckOutcome::Blocked
        );
        assert_eq!(
            streaming_probe_outcome(Err(super::super::streaming::fixture_error(
                Some(503),
                false
            ))),
            CheckOutcome::Unavailable
        );
        assert_eq!(
            streaming_probe_outcome(Err(color_eyre::eyre::eyre!("other"))),
            CheckOutcome::Network
        );
    }

    #[test]
    fn bundled_probe_clip_is_a_usable_16khz_mono_sample() {
        let samples = fixture_samples().expect("bundled probe clip");
        assert!(samples.len() > 16_000);
        assert!(samples.iter().any(|sample| sample.abs() > 0.01));
        assert!(samples[..4_000].iter().all(|sample| *sample == 0.0));
        assert!(
            samples[samples.len() - 4_000..]
                .iter()
                .all(|sample| *sample == 0.0)
        );
    }

    #[test]
    fn http_and_live_statuses_classify_network_blocks_distinctly() {
        assert_eq!(outcome_from_http_status(200), CheckOutcome::Ok);
        assert_eq!(outcome_from_http_status(401), CheckOutcome::Auth);
        for status in [302, 403, 407] {
            assert_eq!(outcome_from_http_status(status), CheckOutcome::Blocked);
        }
        for status in [400, 404, 408, 422, 429, 500, 503] {
            assert_eq!(outcome_from_http_status(status), CheckOutcome::Unavailable);
        }
        assert_eq!(outcome_from_live_status(200), CheckOutcome::Blocked);
        assert_eq!(outcome_from_live_status(302), CheckOutcome::Blocked);
        assert_eq!(outcome_from_live_status(403), CheckOutcome::Blocked);
        assert_eq!(outcome_from_live_status(401), CheckOutcome::Auth);
        assert_eq!(outcome_from_live_status(503), CheckOutcome::Unavailable);
        use crate::openrouter::stats::ErrorKind;
        assert_eq!(live_outcome(ErrorKind::Auth), CheckOutcome::Auth);
        assert_eq!(live_outcome(ErrorKind::Timeout), CheckOutcome::Network);
        assert_eq!(live_outcome(ErrorKind::Network), CheckOutcome::Network);
        assert_eq!(
            live_outcome(ErrorKind::RateLimited),
            CheckOutcome::Unavailable
        );
        assert_eq!(live_outcome(ErrorKind::Server), CheckOutcome::Unavailable);
        assert_eq!(live_outcome(ErrorKind::Rejected), CheckOutcome::Unavailable);
        assert_eq!(
            live_outcome(ErrorKind::InvalidResponse),
            CheckOutcome::Unavailable
        );
        assert!(!CheckOutcome::Empty.usable());
        assert!(
            CheckOutcome::Empty
                .label()
                .contains("No transcription text")
        );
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
        checks.insert(check(
            Provider::Deepgram,
            Transport::Streaming,
            CheckOutcome::Blocked,
        ));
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
            "endu-network-checks-{}-{}-{}",
            std::process::id(),
            now_ms(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(CHECKS_FILE);
        let mut checks = NetworkChecks::with_context("fixture-context".into());
        checks.insert(EndpointCheck {
            provider: Provider::OpenAi,
            transport: Transport::Batch,
            model: "openai::gpt-transcribe".into(),
            outcome: CheckOutcome::Blocked,
            latency_ms: 42,
            checked_at_ms: now_ms() - 1_000,
        });
        checks.insert(EndpointCheck {
            provider: Provider::OpenAi,
            transport: Transport::Streaming,
            model: "openai::gpt-live-transcribe".into(),
            outcome: CheckOutcome::Ok,
            latency_ms: 17,
            checked_at_ms: now_ms(),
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
        // A newer check replaces the old row; an older duplicate is ignored.
        let newer = EndpointCheck {
            provider: Provider::OpenAi,
            transport: Transport::Batch,
            model: "openai::gpt-transcribe".into(),
            outcome: CheckOutcome::Ok,
            latency_ms: 9,
            checked_at_ms: now_ms() + 5,
        };
        checks.insert(newer.clone());
        assert_eq!(checks.checks.len(), 2);
        assert!(!checks.blocked(Provider::OpenAi, Transport::Batch));
        assert!(!checks.failed(Provider::OpenAi, Transport::Streaming));
        checks.insert(EndpointCheck {
            checked_at_ms: now_ms() - 10,
            outcome: CheckOutcome::Blocked,
            ..newer
        });
        assert_eq!(
            checks.outcome(Provider::OpenAi, Transport::Batch),
            Some(CheckOutcome::Ok),
            "an older duplicate cannot overwrite a newer result"
        );
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn corrupt_unknown_files_are_ignored_and_old_checks_remain_until_rechecked() {
        let folder = std::env::temp_dir().join(format!(
            "endu-network-corrupt-{}-{}-{}",
            std::process::id(),
            now_ms(),
            std::thread::current().name().unwrap_or("test")
        ));
        std::fs::create_dir_all(&folder).unwrap();
        let path = folder.join(CHECKS_FILE);
        std::fs::write(&path, b"{ not json").unwrap();
        assert!(NetworkChecks::load_at(&path).is_empty());
        std::fs::write(&path, br#"{"version":99,"context":"x","checks":[]}"#).unwrap();
        assert!(NetworkChecks::load_at(&path).is_empty());
        std::fs::write(
            &path,
            br#"{"version":1,"context":"x","checks":[{"provider":"openai","transport":"batch","model":"x","outcome":"ok","latency_ms":1,"checked_at_ms":1,"extra":true}]}"#,
        )
        .unwrap();
        assert!(NetworkChecks::load_at(&path).is_empty());
        let mut old = NetworkChecks::with_context("fixture".into());
        old.insert(EndpointCheck {
            provider: Provider::OpenAi,
            transport: Transport::Batch,
            model: "x".into(),
            outcome: CheckOutcome::Blocked,
            latency_ms: 1,
            checked_at_ms: 1,
        });
        old.save_at(&path).unwrap();
        let loaded = NetworkChecks::load_at(&path);
        assert!(
            loaded.blocked(Provider::OpenAi, Transport::Batch),
            "checks stay in effect until explicitly rechecked or the endpoint changes"
        );
        assert!(loaded.failed(Provider::OpenAi, Transport::Batch));
        let _ = std::fs::remove_dir_all(folder);
    }

    #[test]
    fn unit_tests_never_run_real_endpoint_probes() {
        let error = check_providers(&Config::default(), &[Provider::Deepgram]).unwrap_err();
        assert!(error.contains("disabled in unit tests"));
    }

    #[test]
    fn checks_stay_scoped_to_the_endpoint_config_and_can_forget_one_provider() {
        let old = Config::default();
        let context = context_fingerprint(&old);
        let mut checks = NetworkChecks::with_context(context.clone());
        checks.insert(EndpointCheck {
            provider: Provider::Deepgram,
            transport: Transport::Batch,
            model: "deepgram::nova-3".into(),
            outcome: CheckOutcome::Blocked,
            latency_ms: 12,
            checked_at_ms: now_ms(),
        });
        checks.insert(EndpointCheck {
            provider: Provider::OpenAi,
            transport: Transport::Streaming,
            model: "openai::gpt-live-transcribe".into(),
            outcome: CheckOutcome::Ok,
            latency_ms: 12,
            checked_at_ms: now_ms(),
        });
        let kept = checks.clone().scoped_to_config(&old);
        assert_eq!(kept, checks);
        assert!(kept.blocked(Provider::Deepgram, Transport::Batch));
        let mut moved = old.clone();
        moved.base_url = "https://proxy.example.test/v1".into();
        let cleared = checks.clone().scoped_to_config(&moved);
        assert!(cleared.is_empty());
        assert_eq!(cleared.context, context_fingerprint(&moved));
        let mut shortened = checks;
        shortened.remove_provider(Provider::Deepgram);
        assert!(
            shortened
                .get(Provider::Deepgram, Transport::Batch)
                .is_none()
        );
        assert_eq!(
            shortened.outcome(Provider::OpenAi, Transport::Streaming),
            Some(CheckOutcome::Ok),
            "removing one provider keeps the other provider's results"
        );
    }

    #[test]
    fn config_context_change_discards_old_checks_and_probe_strips_user_options() {
        let mut config = Config::default();
        config.transcription.models = vec!["openai::gpt-transcribe".into()];
        config.transcription.model_options.insert(
            "openai::gpt-transcribe".into(),
            super::super::ModelOptions {
                language: "pt".into(),
                prompt: "PRIVATE_USER_CONTEXT".into(),
                temperature: Some(0.7),
                ..Default::default()
            },
        );
        let probe = probe_config(&config, "openai::gpt-transcribe");
        let options = options(&probe, "openai::gpt-transcribe");
        assert!(options.prompt.is_empty());
        assert_eq!(options.temperature, None);
        assert_eq!(options.language, "pt");
        assert_eq!(context_fingerprint(&config), context_fingerprint(&probe));
        config.microsoft.endpoint = "https://other.cognitiveservices.azure.com".into();
        assert_ne!(
            context_fingerprint(&Config::default()),
            context_fingerprint(&config)
        );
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
        let targets = provider_targets(&config, &[Provider::Microsoft, Provider::OpenRouter]);
        assert_eq!(
            targets
                .iter()
                .map(|(provider, transport, _)| (*provider, *transport))
                .collect::<Vec<_>>(),
            vec![
                (Provider::OpenRouter, Transport::Batch),
                (Provider::Microsoft, Transport::Batch),
                (Provider::Microsoft, Transport::Streaming),
            ]
        );
    }

    #[test]
    fn corporate_transport_choices_respect_toggle_checks_and_language() {
        let mut config = Config::default();
        let id = "deepgram::nova-3";
        let mut checks = NetworkChecks::default();
        checks.insert(check(
            Provider::Deepgram,
            Transport::Batch,
            CheckOutcome::Blocked,
        ));
        checks.insert(check(
            Provider::Deepgram,
            Transport::Streaming,
            CheckOutcome::Ok,
        ));
        assert!(!use_streaming_for_recorded(&config, id, &checks));
        assert!(!corporate_streaming_retry(&config, id, &checks));
        config.transcription.corporate_network_retry = true;
        assert!(use_streaming_for_recorded(&config, id, &checks));
        assert!(corporate_streaming_retry(&config, id, &checks));
        assert!(!skip_live(&config, id, &checks));
        // Nova-2 with Auto has no valid streaming language and stays on its path.
        assert!(!use_streaming_for_recorded(
            &config,
            "deepgram::nova-2",
            &checks
        ));
        // Unknown results keep the normal path.
        assert!(!use_streaming_for_recorded(
            &config,
            "openai::gpt-transcribe",
            &NetworkChecks::default()
        ));
        assert!(!corporate_streaming_retry(
            &config,
            "elevenlabs::scribe_v2_realtime",
            &NetworkChecks::default()
        ));
        // Auth/transient outcomes are visible failures but do not steer routing.
        let mut non_block = NetworkChecks::default();
        non_block.insert(check(
            Provider::Deepgram,
            Transport::Batch,
            CheckOutcome::Unavailable,
        ));
        assert!(non_block.failed(Provider::Deepgram, Transport::Batch));
        assert!(!non_block.blocked(Provider::Deepgram, Transport::Batch));
        assert!(!use_streaming_for_recorded(&config, id, &non_block));
        // Streaming blocked + batch available skips live; both blocked also skips live.
        let mut checks = NetworkChecks::default();
        checks.insert(check(
            Provider::Deepgram,
            Transport::Streaming,
            CheckOutcome::Blocked,
        ));
        assert!(skip_live(&config, id, &checks));
        assert!(!skip_live(&config, "deepgram::nova-2", &checks));
        checks.insert(check(
            Provider::Deepgram,
            Transport::Batch,
            CheckOutcome::Blocked,
        ));
        assert!(skip_live(&config, id, &checks));
        assert!(!use_streaming_for_recorded(&config, id, &checks));
        // Streaming-only models retry only when a fresh check verified streaming.
        let mut streaming_only = NetworkChecks::default();
        assert!(!corporate_streaming_retry(
            &config,
            "elevenlabs::scribe_v2_realtime",
            &streaming_only
        ));
        streaming_only.insert(check(
            Provider::ElevenLabs,
            Transport::Streaming,
            CheckOutcome::Ok,
        ));
        assert!(corporate_streaming_retry(
            &config,
            "elevenlabs::scribe_v2_realtime",
            &streaming_only
        ));
    }
}
