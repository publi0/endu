//! The shared HTTP agent for recorded uploads and their warm-up. Pooled
//! sockets that may have crossed a sleep or a long idle are never reused.

use std::collections::HashMap;
use std::sync::{LazyLock, Mutex};
use std::time::{Duration, Instant, SystemTime};

/// Pooled sockets retire before the shortest measured server idle close that
/// is worth keeping (Meta ~70 s; xAI ~200 s; OpenAI, OpenRouter, ElevenLabs
/// and Google longer). Deepgram's 5 s is `batch::closes_idle_quickly`.
pub(super) const POOL_IDLE: Duration = Duration::from_secs(55);
/// Wall time running this far ahead of `Instant`, which stops while the Mac
/// sleeps, means pooled sockets crossed a sleep and only look young.
const SLEEP_SLACK: Duration = Duration::from_secs(5);

/// One agent for every recorded upload, so retries, fallbacks to the same host
/// and consecutive dictations reuse a pooled TLS connection. Closed idle
/// connections are probed and replaced before use.
pub(super) static AGENT: LazyLock<HttpPool> = LazyLock::new(HttpPool::new);

pub(super) struct HttpPool {
    state: Mutex<PoolState>,
}

struct PoolState {
    agent: ureq::Agent,
    /// Bumped whenever `agent` (and with it every pooled socket) is replaced.
    generation: u64,
    /// Wall and monotonic time when `agent` was created, so an unused/failed
    /// agent (e.g. built at `--autostart` before VPN/PAC came up) still
    /// refreshes after `POOL_IDLE` or sleep.
    created: (SystemTime, Instant),
    /// Wall and monotonic time of the last request that returned a socket.
    last_use: Option<(SystemTime, Instant)>,
    /// Origins (scheme and authority) that returned a socket to this agent's
    /// pool and when each origin last did so, so per-origin idle expiry stays
    /// accurate when alternating between providers.
    pooled: HashMap<String, (SystemTime, Instant)>,
}

/// The agent one request uses, and whether it may be handed a pooled socket.
pub(super) struct Checkout {
    pub(super) agent: ureq::Agent,
    generation: u64,
    pub(super) pooled: bool,
}

/// Builds a `ureq` TLS config that trusts the operating system's CA store
/// (including corporate TLS-inspection CAs in `/etc/pki/ca-trust` on RHEL 9),
/// falling back to `WebPki` if no native certificates are available.
pub(crate) fn tls_config() -> ureq::tls::TlsConfig {
    static NATIVE_CERTS: LazyLock<Vec<ureq::tls::Certificate<'static>>> = LazyLock::new(|| {
        let loaded = rustls_native_certs::load_native_certs();
        if !loaded.errors.is_empty() {
            tracing::debug!(
                errors = loaded.errors.len(),
                "some OS root certificates could not be loaded"
            );
        }
        loaded
            .certs
            .into_iter()
            .map(|der| ureq::tls::Certificate::from_der(der.as_ref()).to_owned())
            .collect()
    });
    if NATIVE_CERTS.is_empty() {
        ureq::tls::TlsConfig::builder()
            .root_certs(ureq::tls::RootCerts::WebPki)
            .build()
    } else {
        ureq::tls::TlsConfig::builder()
            .root_certs(ureq::tls::RootCerts::new_with_certs(
                NATIVE_CERTS.as_slice(),
            ))
            .build()
    }
}

/// Configures a `ureq` agent builder with OS native root CAs and, on Linux
/// desktop launches without shell proxy env vars, GNOME's configured proxy
/// (`manual` or `.pac` `auto`).
pub(crate) fn configure_agent(
    builder: ureq::config::ConfigBuilder<ureq::typestate::AgentScope>,
) -> ureq::config::ConfigBuilder<ureq::typestate::AgentScope> {
    // Always set the proxy explicitly (including `None` for direct) so
    // ureq's env default — which has no loopback bypass — never applies.
    builder
        .tls_config(tls_config())
        .proxy(super::proxy::ureq_proxy())
}

fn pool_agent() -> ureq::Agent {
    ureq::Agent::new_with_config(
        configure_agent(
            ureq::Agent::config_builder()
                .http_status_as_error(false)
                .max_redirects(0)
                .max_idle_age(POOL_IDLE),
        )
        .build(),
    )
}

impl HttpPool {
    pub(super) fn new() -> Self {
        Self {
            state: Mutex::new(PoolState {
                agent: pool_agent(),
                generation: 0,
                created: (SystemTime::now(), Instant::now()),
                last_use: None,
                pooled: Default::default(),
            }),
        }
    }

    /// The agent for a request to `origin`. When the pool is suspect, the whole
    /// agent is replaced: pooled sockets are per host while the sleep evidence
    /// is global, so evicting only this origin would leave stale sockets to
    /// other hosts looking young. Requests in flight keep the old agent and
    /// return their sockets to its discarded pool.
    pub(super) fn checkout(&self, origin: Option<&str>) -> Checkout {
        self.checkout_at(origin, SystemTime::now(), Instant::now())
    }

    pub(super) fn checkout_at(
        &self,
        origin: Option<&str>,
        wall: SystemTime,
        now: Instant,
    ) -> Checkout {
        let stale_generation = {
            let state = self.state.lock().unwrap_or_else(|e| e.into_inner());
            pool_suspect(state.last_use.or(Some(state.created)), wall, now)
                .then_some(state.generation)
        };
        // Build any replacement agent outside `self.state` so a slow Linux
        // GNOME/PAC proxy probe during prewarm never blocks dictation uploads.
        let replacement = stale_generation.map(|_| pool_agent());
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if let (Some(stale_gen), Some(fresh_agent)) = (stale_generation, replacement)
            && state.generation == stale_gen
        {
            state.agent = fresh_agent;
            state.generation = state.generation.wrapping_add(1);
            state.created = (wall, now);
            state.last_use = None;
            state.pooled.clear();
        }
        let pooled = origin.is_some_and(|origin| {
            let fresh = state
                .pooled
                .get(origin)
                .copied()
                .is_some_and(|last| !pool_suspect(Some(last), wall, now));
            if !fresh {
                state.pooled.remove(origin);
            }
            fresh
        });
        Checkout {
            agent: state.agent.clone(),
            generation: state.generation,
            pooled,
        }
    }

    /// Records that a request through `checkout` returned its socket to the pool.
    pub(super) fn used(&self, checkout: &Checkout, origin: Option<&str>) {
        let mut state = self.state.lock().unwrap_or_else(|e| e.into_inner());
        if state.generation != checkout.generation {
            return;
        }
        let stamp = (SystemTime::now(), Instant::now());
        state.last_use = Some(stamp);
        if let Some(origin) = origin {
            state.pooled.insert(origin.to_owned(), stamp);
        }
    }
}

/// The pool key ureq uses for `url`: scheme and authority.
pub(super) fn origin(url: &str) -> Option<String> {
    let uri = url.parse::<ureq::http::Uri>().ok()?;
    Some(format!("{}://{}", uri.scheme_str()?, uri.authority()?))
}

/// Whether every pooled socket may be dead although its `Instant` age is
/// young: the Mac slept since the last use, or the wall clock says it is old.
/// A clock set backwards is treated the same; a fresh socket only costs TLS.
fn pool_suspect(last: Option<(SystemTime, Instant)>, wall: SystemTime, now: Instant) -> bool {
    let Some((last_wall, last_now)) = last else {
        return false;
    };
    let Ok(wall_elapsed) = wall.duration_since(last_wall) else {
        return true;
    };
    wall_elapsed >= POOL_IDLE
        || wall_elapsed
            > now
                .saturating_duration_since(last_now)
                .saturating_add(SLEEP_SLACK)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn pooled_sockets_are_bypassed_after_sleep_or_long_idle() {
        let wall = SystemTime::now();
        let now = Instant::now();
        assert!(!pool_suspect(None, wall, now));
        let recent = Some((wall, now));
        assert!(!pool_suspect(
            recent,
            wall + Duration::from_secs(20),
            now + Duration::from_secs(20)
        ));
        // Instant stood still across a 10-minute sleep.
        assert!(pool_suspect(
            recent,
            wall + Duration::from_secs(600),
            now + Duration::from_secs(1)
        ));
        assert!(pool_suspect(
            recent,
            wall + Duration::from_secs(20),
            now + Duration::from_secs(2)
        ));
        assert!(pool_suspect(recent, wall + POOL_IDLE, now + POOL_IDLE));
        // A clock set backwards cannot vouch for the socket either.
        assert!(pool_suspect(recent, wall - Duration::from_secs(1), now));
    }

    #[test]
    fn unused_pool_refreshes_agent_after_idle_or_sleep() {
        let pool = HttpPool::new();
        let wall = SystemTime::now();
        let now = Instant::now();
        let initial = pool.checkout_at(None, wall, now);
        assert_eq!(initial.generation, 0);
        // Even if `used()` was never called (e.g. failed before VPN came up),
        // the pool must refresh after `POOL_IDLE` so GNOME/PAC proxy state is re-probed.
        let refreshed = pool.checkout_at(None, wall + POOL_IDLE, now + POOL_IDLE);
        assert_eq!(refreshed.generation, 1);
    }
}
