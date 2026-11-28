use std::time::Duration;

/// Configuration of the reaper of temporary workers left behind by jobs that
/// never reached the end of their processing (see `TempWorkerReaper`).
///
/// # Environment Variables
/// - `TEMP_WORKER_REAP_INTERVAL_SEC`: Reaping interval in seconds (default:
///   600, 0 disables reaping)
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct TempWorkerReapConfig {
    pub interval_sec: u64,
}

impl TempWorkerReapConfig {
    pub const DEFAULT_INTERVAL_SEC: u64 = 600;
    /// The grace never goes below this, however short the interval: until it
    /// passes, a new temp worker may still be waiting for its job to be
    /// enqueued (a slow Redis can hold the enqueue for a while).
    pub const MIN_GRACE_SEC: u64 = 300;

    pub fn from_env() -> Self {
        Self::parse(
            std::env::var("TEMP_WORKER_REAP_INTERVAL_SEC")
                .ok()
                .as_deref(),
        )
    }

    fn parse(interval_sec: Option<&str>) -> Self {
        // As the other settings here, an invalid value falls back to the default.
        Self {
            interval_sec: interval_sec
                .and_then(|value| value.trim().parse().ok())
                .unwrap_or(Self::DEFAULT_INTERVAL_SEC),
        }
    }

    pub fn enabled(&self) -> bool {
        self.interval_sec > 0
    }

    pub fn interval(&self) -> Duration {
        Duration::from_secs(self.interval_sec)
    }

    /// How old a temp worker without a job status must be before it is
    /// reaped.
    pub fn grace(&self) -> Duration {
        Duration::from_secs(self.interval_sec.max(Self::MIN_GRACE_SEC))
    }
}

impl Default for TempWorkerReapConfig {
    fn default() -> Self {
        Self {
            interval_sec: Self::DEFAULT_INTERVAL_SEC,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn the_interval_defaults_to_ten_minutes() {
        assert_eq!(TempWorkerReapConfig::parse(None).interval_sec, 600);
        assert_eq!(TempWorkerReapConfig::parse(Some("")).interval_sec, 600);
        assert_eq!(TempWorkerReapConfig::default().interval_sec, 600);
    }

    #[test]
    fn zero_disables_reaping() {
        let config = TempWorkerReapConfig::parse(Some("0"));
        assert!(!config.enabled());
        assert!(TempWorkerReapConfig::parse(Some("1")).enabled());
    }

    #[test]
    fn an_invalid_interval_falls_back_to_the_default() {
        for value in ["-1", "ten", "1.5"] {
            assert_eq!(
                TempWorkerReapConfig::parse(Some(value)).interval_sec,
                600,
                "{value}"
            );
        }
    }

    #[test]
    fn the_grace_is_the_interval_but_never_below_five_minutes() {
        let grace = |v: &str| TempWorkerReapConfig::parse(Some(v)).grace();
        assert_eq!(grace("10"), Duration::from_secs(300));
        assert_eq!(grace("300"), Duration::from_secs(300));
        assert_eq!(grace("900"), Duration::from_secs(900));
    }
}
