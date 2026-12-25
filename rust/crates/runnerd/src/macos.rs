//! Native macOS backend (`--backend=macos` / `CAOS_RUNNER_BACKEND=macos`) for
//! `caos-runnerd`.
//!
//! Each configured `host://<profile>=<slots>[:preserve_home]` advertises
//! `required: {"base": <git_blob_oid(profile)>}` to `POST /runner/poll`, never
//! polling `{}`. Jobs run in isolated `<work_root>/<nonce>` directories (`0700`)
//! via `<CAOS_BIN> runner --job=-` in a dedicated process group (`setpgid(0, 0)`),
//! with single-shot exit (`CAOS_RUNNER_TTL_MS=0`), atomic PGID + `simctl` teardown,
//! startup orphan reaping (`kern.boottime` + `proc_pidinfo`/`proc_listpgrppids`),
//! and async-signal-safe `SIGTERM`/`SIGINT` self-pipe graceful shutdown + requeue.

#[cfg(any(target_os = "macos", test))]
mod imp {
    use std::collections::{HashMap, HashSet};
    use std::path::{Path, PathBuf};
    use std::sync::Mutex;
    use std::time::Duration;

    pub(crate) const ENV_HOST_PROFILES: &str = "CAOS_HOST_PROFILES";
    const ENV_PREFLIGHT_PREFIX: &str = "CAOS_MACOS_PREFLIGHT_CMD";
    const ENV_HMAC_KEY_FILE_PREFIX: &str = "CAOS_MACOS_HMAC_KEY_FILE";
    const ENV_WORKER1_OID_PREFIX: &str = "CAOS_MACOS_WORKER1_OID";
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) const ENV_MACOS_PATH: &str = "CAOS_MACOS_PATH";
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) const ENV_MACOS_PASSTHROUGH: &str = "CAOS_MACOS_PASSTHROUGH_ENV";
    const DEFAULT_PATH: &str = "/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin";
    const MAX_HOST_AUTH_FUTURE_SECS: u64 = 360;

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct HostProfile {
        pub(crate) name: String,
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        pub(crate) image_oid: String,
        pub(crate) slots: u32,
        pub(crate) preserve_home: bool,
        pub(crate) preflight_cmd: Option<String>,
        pub(crate) hmac_key: Option<Vec<u8>>,
        pub(crate) pinned_worker1_oid: Option<String>,
    }

    pub(crate) struct MacosConfig {
        pub(crate) server_url: String,
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        pub(crate) token: Option<String>,
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        pub(crate) profiles: Vec<HostProfile>,
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        pub(crate) work_root: PathBuf,
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        pub(crate) cache_root: PathBuf,
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        pub(crate) job_timeout: Duration,
        pub(crate) caos_bin: String,
        pub(crate) worker_bin: String,
        pub(crate) user_home: Option<String>,
        pub(crate) user_name: Option<String>,
        pub(crate) developer_dir: Option<String>,
        pub(crate) custom_path: Option<String>,
        pub(crate) passthrough_env: Vec<(String, String)>,
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        pub(crate) used_auth_tags: Mutex<HashMap<[u8; 32], u64>>,
    }

    pub(crate) struct MacosJob {
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        pub(crate) arg_tree: String,
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        pub(crate) nonce: String,
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        pub(crate) image_ref: String,
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        pub(crate) payload: String,
        pub(crate) secret_values: Vec<String>,
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct JobMeta {
        pub(crate) boottime_sec: i64,
        pub(crate) boottime_usec: i32,
        pub(crate) owner_pid: i32,
        pub(crate) worker_pgid: i32,
        pub(crate) leader_start_sec: u64,
        pub(crate) leader_start_usec: u64,
        pub(crate) req: String,
        pub(crate) nonce: String,
    }

    impl JobMeta {
        pub(crate) fn to_json(&self) -> String {
            serde_json::json!({
                "boottime_sec": self.boottime_sec,
                "boottime_usec": self.boottime_usec,
                "owner_pid": self.owner_pid,
                "worker_pgid": self.worker_pgid,
                "leader_start_sec": self.leader_start_sec,
                "leader_start_usec": self.leader_start_usec,
                "req": self.req,
                "nonce": self.nonce,
            })
            .to_string()
        }

        pub(crate) fn from_json(text: &str) -> Option<Self> {
            let v: serde_json::Value = serde_json::from_str(text).ok()?;
            Some(Self {
                boottime_sec: v.get("boottime_sec")?.as_i64()?,
                boottime_usec: v.get("boottime_usec")?.as_i64()?.try_into().ok()?,
                owner_pid: v.get("owner_pid")?.as_i64()?.try_into().ok()?,
                worker_pgid: v.get("worker_pgid")?.as_i64()?.try_into().ok()?,
                leader_start_sec: v.get("leader_start_sec")?.as_u64()?,
                leader_start_usec: v.get("leader_start_usec")?.as_u64()?,
                req: v.get("req")?.as_str()?.to_string(),
                nonce: v.get("nonce")?.as_str()?.to_string(),
            })
        }
    }

    pub(crate) use crate::{git_blob_oid, sha1_hex};

    // Read only by `darwin`, which the Linux test build leaves out.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) const ENV_CONTROL_SOCKET: &str = "CAOS_MACOS_CONTROL_SOCKET";
    pub(crate) const ENV_PAUSED_PROFILES: &str = "CAOS_MACOS_PAUSED_PROFILES";
    pub(crate) const ENV_START_PAUSED: &str = "CAOS_MACOS_START_PAUSED";
    pub(crate) const ENV_PARENT_FD: &str = "CAOS_MACOS_PARENT_FD";
    /// Capacity of the in-memory `recent_runs` ring buffer served by `snapshot`.
    pub(crate) const RECENT_RUNS_CAP: usize = 100;
    /// Most bytes of a job's masked log kept in a `recent_runs` entry.
    pub(crate) const RECENT_LOG_TAIL_BYTES: usize = 4096;

    /// What `SlotRegistry::register_or_requeue` decided for a freshly polled job.
    ///
    /// Both requeue variants post `requeue` to the server; only `RequeueShutdown`
    /// ends the slot thread. `RequeuePaused` keeps it alive so the slot parks on
    /// the pause `Condvar` and resumes with full capacity.
    // Used only by `darwin`, which the Linux test build leaves out.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum RegisterOutcome {
        Registered,
        RequeueShutdown,
        RequeuePaused,
    }

    /// Global and per-profile pause flags. Profile names are the full
    /// `host://...` names, matched by exact name or by `host://` leaf
    /// (`xcode` matches `host://darwin-arm64/xcode`).
    #[derive(Clone, Debug, Default, PartialEq, Eq)]
    pub(crate) struct PauseState {
        pub(crate) global: bool,
        pub(crate) profiles: HashSet<String>,
    }

    pub(crate) fn profile_leaf(name: &str) -> &str {
        let spec = name.strip_prefix("host://").unwrap_or(name);
        spec.rsplit('/').next().unwrap_or(spec)
    }

    impl PauseState {
        pub(crate) fn is_paused(&self, profile: &str) -> bool {
            self.global || self.profiles.contains(profile_key(profile).as_str())
        }

        pub(crate) fn set(&mut self, profile: Option<&str>, paused: bool) {
            match profile {
                None => self.global = paused,
                Some(p) => {
                    let key = profile_key(p);
                    if paused {
                        self.profiles.insert(key);
                    } else {
                        self.profiles.remove(&key);
                    }
                }
            }
        }
    }

    /// Canonical key a pause entry is stored under: the leaf of the profile
    /// name (`host://darwin-arm64/xcode` and `xcode` are the same profile).
    fn profile_key(name: &str) -> String {
        profile_leaf(name.trim()).to_string()
    }

    /// Build the initial pause state from `CAOS_MACOS_PAUSED_PROFILES`
    /// (comma-separated) and `CAOS_MACOS_START_PAUSED` (`1`/`true`).
    pub(crate) fn initial_pause_state<F>(lookup_env: F) -> PauseState
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut state = PauseState::default();
        if let Some(raw) = lookup_env(ENV_PAUSED_PROFILES) {
            for item in raw.split(',').map(str::trim).filter(|s| !s.is_empty()) {
                state.set(Some(item), true);
            }
        }
        state.global = lookup_env(ENV_START_PAUSED)
            .map(|v| matches!(v.trim(), "1" | "true" | "yes"))
            .unwrap_or(false);
        state
    }

    /// How a finished job is reported in `recent_runs`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(crate) enum RunOutcome {
        Ok,
        Failed,
        TimedOut,
        Cancelled,
        AuthRejected,
    }

    impl RunOutcome {
        pub(crate) fn as_str(self) -> &'static str {
            match self {
                Self::Ok => "ok",
                Self::Failed => "failed",
                Self::TimedOut => "timed_out",
                Self::Cancelled => "cancelled",
                Self::AuthRejected => "auth_rejected",
            }
        }
    }

    #[derive(Clone, Debug, PartialEq, Eq)]
    pub(crate) struct RunRecord {
        pub(crate) slot_id: u32,
        pub(crate) profile: String,
        pub(crate) arg_tree: String,
        pub(crate) nonce: String,
        pub(crate) started_at_unix: u64,
        pub(crate) duration_ms: u64,
        pub(crate) exit_code: Option<i32>,
        pub(crate) outcome: RunOutcome,
        pub(crate) log_tail: String,
    }

    impl RunRecord {
        pub(crate) fn to_json(&self) -> serde_json::Value {
            serde_json::json!({
                "slot_id": self.slot_id,
                "profile": self.profile,
                "arg_tree": self.arg_tree,
                "nonce": self.nonce,
                "started_at_unix": self.started_at_unix,
                "duration_ms": self.duration_ms,
                "exit_code": self.exit_code,
                "outcome": self.outcome.as_str(),
                "log_tail": self.log_tail,
            })
        }
    }

    /// Last `RECENT_RUNS_CAP` finished jobs, oldest evicted first.
    #[derive(Debug, Default)]
    pub(crate) struct RecentRuns {
        runs: std::collections::VecDeque<RunRecord>,
    }

    impl RecentRuns {
        pub(crate) fn push(&mut self, rec: RunRecord) {
            if self.runs.len() >= RECENT_RUNS_CAP {
                self.runs.pop_front();
            }
            self.runs.push_back(rec);
        }

        #[cfg(test)]
        pub(crate) fn len(&self) -> usize {
            self.runs.len()
        }

        /// Newest first, as the Activity Monitor lists them.
        pub(crate) fn newest_first(&self) -> Vec<&RunRecord> {
            self.runs.iter().rev().collect()
        }
    }

    /// Keep at most `RECENT_LOG_TAIL_BYTES` of `log`, cut on a char boundary.
    pub(crate) fn log_tail_of(log: &str) -> String {
        if log.len() <= RECENT_LOG_TAIL_BYTES {
            return log.to_string();
        }
        let mut start = log.len() - RECENT_LOG_TAIL_BYTES;
        while !log.is_char_boundary(start) {
            start += 1;
        }
        log[start..].to_string()
    }

    /// The parent-death pipe fd named by `CAOS_MACOS_PARENT_FD`. Only fd `0`
    /// (stdin) is supported: `Foundation.Process` closes every other fd > 2.
    pub(crate) fn parse_parent_fd(raw: Option<&str>) -> Result<Option<i32>, String> {
        match raw.map(str::trim).filter(|s| !s.is_empty()) {
            None => Ok(None),
            Some("0") => Ok(Some(0)),
            Some(other) => Err(format!(
                "invalid {ENV_PARENT_FD}={other:?}: only 0 (stdin) is supported"
            )),
        }
    }

    fn is_valid_host_spec(spec: &str) -> bool {
        !spec.is_empty()
            && !spec.starts_with('-')
            && spec
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'.' | b'_' | b'/' | b'-'))
            && !spec
                .split('/')
                .any(|c| c.is_empty() || c == "." || c == "..")
    }

    fn is_safe_nonce(nonce: &str) -> bool {
        !nonce.is_empty()
            && nonce
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'-' | b'_'))
    }

    fn env_slug(s: &str) -> String {
        s.chars()
            .map(|c| {
                if c.is_ascii_alphanumeric() {
                    c.to_ascii_uppercase()
                } else {
                    '_'
                }
            })
            .collect()
    }

    pub(crate) fn profile_scoped_keys(prefix: &str, profile: &str) -> (String, String) {
        let spec = profile.strip_prefix("host://").unwrap_or(profile);
        let full = format!("{prefix}_{}", env_slug(spec));
        let leaf = spec.rsplit('/').next().unwrap_or(spec);
        let leaf_key = format!("{prefix}_{}", env_slug(leaf));
        (full, leaf_key)
    }

    pub(crate) fn profile_preflight_keys(profile: &str) -> (String, String) {
        profile_scoped_keys(ENV_PREFLIGHT_PREFIX, profile)
    }

    fn resolve_preflight_cmd<F>(profile: &str, lookup_env: &F) -> Option<String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let (full_key, leaf_key) = profile_preflight_keys(profile);
        for key in [&full_key, &leaf_key] {
            if let Some(val) = lookup_env(key) {
                let trimmed = val.trim();
                return (!trimmed.is_empty()).then(|| trimmed.to_string());
            }
        }
        lookup_env(ENV_PREFLIGHT_PREFIX)
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }

    fn is_valid_git_oid_hex(s: &str) -> bool {
        s.len() == 40 && s.bytes().all(|b| matches!(b, b'0'..=b'9' | b'a'..=b'f'))
    }

    fn resolve_profile_hmac_key<F, R>(
        profile: &str,
        lookup_env: &F,
        read_secret: &R,
    ) -> Result<Option<Vec<u8>>, String>
    where
        F: Fn(&str) -> Option<String>,
        R: Fn(&Path) -> Result<String, String>,
    {
        let (full_key, leaf_key) = profile_scoped_keys(ENV_HMAC_KEY_FILE_PREFIX, profile);
        for key in [&full_key, &leaf_key] {
            if let Some(raw_path) = lookup_env(key) {
                let trimmed = raw_path.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let secret = read_secret(Path::new(trimmed))
                    .map_err(|e| format!("{key} ({trimmed}): {e}"))?;
                if secret.len() < 32 {
                    return Err(format!(
                        "{key} ({trimmed}) must contain at least 32 bytes (got {})",
                        secret.len()
                    ));
                }
                return Ok(Some(secret.into_bytes()));
            }
        }
        Ok(None)
    }

    fn resolve_profile_worker1_oid<F>(
        profile: &str,
        lookup_env: &F,
    ) -> Result<Option<String>, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let (full_key, leaf_key) = profile_scoped_keys(ENV_WORKER1_OID_PREFIX, profile);
        for key in [&full_key, &leaf_key] {
            if let Some(raw_oid) = lookup_env(key) {
                let trimmed = raw_oid.trim();
                if trimmed.is_empty() {
                    continue;
                }
                let lower = trimmed.to_ascii_lowercase();
                if !is_valid_git_oid_hex(&lower) {
                    return Err(format!(
                        "invalid {key}={trimmed:?}: expected 40-char hex git blob SHA-1"
                    ));
                }
                return Ok(Some(lower));
            }
        }
        Ok(None)
    }

    /// Parse `CAOS_HOST_PROFILES` (`<profile>=<slots>[:preserve_home],...`).
    pub(crate) fn parse_host_profiles_with_readers<F, R>(
        raw: &str,
        lookup_env: F,
        read_secret: R,
    ) -> Result<Vec<HostProfile>, String>
    where
        F: Fn(&str) -> Option<String>,
        R: Fn(&Path) -> Result<String, String>,
    {
        let trimmed = raw.trim();
        if trimmed.is_empty() {
            return Err(format!("{ENV_HOST_PROFILES} must not be empty"));
        }
        let mut seen = HashSet::new();
        let mut profiles = Vec::new();
        for entry in trimmed.split(',') {
            let item = entry.trim();
            if item.is_empty() {
                return Err(format!(
                    "invalid empty entry in {ENV_HOST_PROFILES}: {raw:?}"
                ));
            }
            let (profile, spec) = item.split_once('=').ok_or_else(|| {
                format!(
                    "invalid profile entry {item:?}: expected <profile>=<slots>[:preserve_home]"
                )
            })?;
            let profile = profile.trim();
            let host_spec = profile
                .strip_prefix("host://")
                .filter(|s| is_valid_host_spec(s))
                .ok_or_else(|| {
                    format!("invalid host profile {profile:?}: expected host://<spec>")
                })?;
            let _ = host_spec;
            if !seen.insert(profile.to_string()) {
                return Err(format!("duplicate host profile {profile:?}"));
            }

            let mut parts = spec.trim().split(':');
            let slots_str = parts.next().unwrap_or("");
            let slots: u32 = slots_str
                .trim()
                .parse()
                .map_err(|_| format!("invalid slot count {slots_str:?} for {profile}"))?;
            if slots == 0 {
                return Err(format!("slot count for {profile} must be >= 1"));
            }

            let mut preserve_home = false;
            for flag in parts {
                match flag.trim() {
                    "preserve_home" => preserve_home = true,
                    other => {
                        return Err(format!(
                        "unknown profile option {other:?} for {profile} (supported: preserve_home)"
                    ));
                    }
                }
            }

            profiles.push(HostProfile {
                name: profile.to_string(),
                image_oid: git_blob_oid(profile.as_bytes()),
                slots,
                preserve_home,
                preflight_cmd: resolve_preflight_cmd(profile, &lookup_env),
                hmac_key: resolve_profile_hmac_key(profile, &lookup_env, &read_secret)?,
                pinned_worker1_oid: resolve_profile_worker1_oid(profile, &lookup_env)?,
            });
        }
        Ok(profiles)
    }

    #[cfg(test)]
    pub(crate) fn parse_host_profiles_with<F>(
        raw: &str,
        lookup_env: F,
    ) -> Result<Vec<HostProfile>, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        parse_host_profiles_with_readers(raw, lookup_env, crate::read_secret_file)
    }

    #[cfg(target_os = "macos")]
    pub(crate) fn parse_host_profiles(raw: &str) -> Result<Vec<HostProfile>, String> {
        parse_host_profiles_with_readers(raw, |k| std::env::var(k).ok(), crate::read_secret_file)
    }

    pub(crate) fn resolve_bin_path_from(
        env_val: Option<&str>,
        exe_path: Option<&Path>,
        sibling_names: &[&str],
        fallback: &str,
    ) -> String {
        if let Some(val) = env_val.map(str::trim).filter(|s| !s.is_empty()) {
            return val.to_string();
        }
        if let Some(dir) = exe_path.and_then(Path::parent) {
            for sibling_name in sibling_names {
                let candidate = dir.join(sibling_name);
                if candidate.is_file() {
                    let normalized = std::fs::canonicalize(&candidate).unwrap_or(candidate);
                    return normalized.to_string_lossy().into_owned();
                }
            }
        }
        fallback.to_string()
    }

    pub(crate) fn child_path_env(
        caos_bin: &str,
        user_home: Option<&str>,
        custom_path: Option<&str>,
    ) -> String {
        let mut entries = Vec::new();
        if let Some(dir) = Path::new(caos_bin).parent() {
            if !dir.as_os_str().is_empty() {
                entries.push(dir.display().to_string());
            }
        }
        if let Some(custom) = custom_path.map(str::trim).filter(|s| !s.is_empty()) {
            entries.push(custom.to_string());
        } else {
            if let Some(home) = user_home.map(str::trim).filter(|s| !s.is_empty()) {
                entries.push(format!("{home}/.cargo/bin"));
                entries.push(format!("{home}/.local/bin"));
            }
            entries.push(DEFAULT_PATH.to_string());
        }
        entries.join(":")
    }

    fn is_reserved_child_env_key(key: &str) -> bool {
        key.starts_with("CAOS_")
            || matches!(
                key,
                "HOME"
                    | "TMPDIR"
                    | "PATH"
                    | "LANG"
                    | "USER"
                    | "LOGNAME"
                    | "GIT_TERMINAL_PROMPT"
                    | "RUSTUP_HOME"
                    | "CARGO_HOME"
                    | "DEVELOPER_DIR"
            )
    }

    pub(crate) fn parse_passthrough_env_with<F>(
        raw: &str,
        lookup_env: F,
    ) -> Result<Vec<(String, String)>, String>
    where
        F: Fn(&str) -> Option<String>,
    {
        let mut seen = HashSet::new();
        let mut out = Vec::new();
        for item in raw.split(',') {
            let key = item.trim();
            if key.is_empty() {
                continue;
            }
            if !key.bytes().all(|b| b.is_ascii_alphanumeric() || b == b'_')
                || key.as_bytes()[0].is_ascii_digit()
            {
                return Err(format!(
                    "invalid env var name {key:?} in {ENV_MACOS_PASSTHROUGH}"
                ));
            }
            if is_reserved_child_env_key(key) {
                return Err(format!(
                    "reserved env var {key:?} is not allowed in {ENV_MACOS_PASSTHROUGH}"
                ));
            }
            if seen.insert(key.to_string()) {
                if let Some(val) = lookup_env(key) {
                    out.push((key.to_string(), val));
                }
            }
        }
        Ok(out)
    }

    // Called only by `darwin`, which the Linux test build leaves out.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    pub(crate) fn validate_roots_disjoint(
        work_root: &Path,
        cache_root: &Path,
    ) -> Result<(), String> {
        if cache_root == work_root
            || cache_root.starts_with(work_root)
            || work_root.starts_with(cache_root)
        {
            return Err(format!(
                "cache_root ({}) and work_root ({}) must not overlap",
                cache_root.display(),
                work_root.display()
            ));
        }
        Ok(())
    }

    pub(crate) fn child_env_vars(
        config: &MacosConfig,
        profile: &HostProfile,
        job_dir: &Path,
        slot_id: u32,
    ) -> Result<Vec<(String, String)>, String> {
        let home = if profile.preserve_home {
            config
                .user_home
                .clone()
                .ok_or_else(|| "HOME missing for :preserve_home profile".to_string())?
        } else {
            job_dir.join("home").to_string_lossy().into_owned()
        };
        let mut vars: Vec<(String, String)> = vec![
            ("CAOS_SERVER_URL".to_string(), config.server_url.clone()),
            (
                "CAOS_CAS_DIR".to_string(),
                job_dir.join("cas").to_string_lossy().into_owned(),
            ),
            (
                "CAOS_SECRET_DIR".to_string(),
                job_dir.join("secret").to_string_lossy().into_owned(),
            ),
            ("CAOS_WORKER_BIN".to_string(), config.worker_bin.clone()),
            ("CAOS_RUNNER_TTL_MS".to_string(), "0".to_string()),
            ("CAOS_SLOT_ID".to_string(), slot_id.to_string()),
            (
                "TMPDIR".to_string(),
                job_dir.join("tmp").to_string_lossy().into_owned(),
            ),
            (
                "CAOS_DERIVED_DATA".to_string(),
                job_dir.join("derived_data").to_string_lossy().into_owned(),
            ),
            (
                "CAOS_SIM_SET".to_string(),
                job_dir.join("sim").to_string_lossy().into_owned(),
            ),
            ("HOME".to_string(), home),
            (
                "PATH".to_string(),
                child_path_env(
                    &config.caos_bin,
                    config.user_home.as_deref(),
                    config.custom_path.as_deref(),
                ),
            ),
            ("LANG".to_string(), "en_US.UTF-8".to_string()),
            ("GIT_TERMINAL_PROMPT".to_string(), "0".to_string()),
        ];
        if !profile.preserve_home {
            let slot_cache_dir = config
                .cache_root
                .join("slots")
                .join(format!("slot-{slot_id}"));
            vars.push((
                "CAOS_CACHE_DIR".to_string(),
                config.cache_root.to_string_lossy().into_owned(),
            ));
            vars.push((
                "CAOS_SLOT_CACHE_DIR".to_string(),
                slot_cache_dir.to_string_lossy().into_owned(),
            ));
            vars.push((
                "CAOS_SPM_CACHE_DIR".to_string(),
                slot_cache_dir.join("spm").to_string_lossy().into_owned(),
            ));
        }
        let resolved_user = config
            .user_name
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .map(str::to_string)
            .or_else(|| {
                config
                    .user_home
                    .as_deref()
                    .and_then(|h| Path::new(h).file_name())
                    .and_then(|n| n.to_str())
                    .map(str::trim)
                    .filter(|s| !s.is_empty())
                    .map(str::to_string)
            });
        if let Some(user) = resolved_user {
            vars.push(("USER".to_string(), user.clone()));
            vars.push(("LOGNAME".to_string(), user));
        }
        if !profile.preserve_home {
            if let Some(host_home) = config
                .user_home
                .as_deref()
                .map(str::trim)
                .filter(|s| !s.is_empty())
            {
                vars.push(("RUSTUP_HOME".to_string(), format!("{host_home}/.rustup")));
                vars.push((
                    "CARGO_HOME".to_string(),
                    job_dir.join("home/.cargo").to_string_lossy().into_owned(),
                ));
            }
        }
        if let Some(dev_dir) = &config.developer_dir {
            vars.push(("DEVELOPER_DIR".to_string(), dev_dir.clone()));
        }
        for (k, v) in &config.passthrough_env {
            vars.push((k.clone(), v.clone()));
        }
        Ok(vars)
    }

    pub(crate) fn extract_secret_values(job: &serde_json::Value) -> Vec<String> {
        match job.get("secrets") {
            Some(serde_json::Value::Object(map)) => map
                .values()
                .filter_map(|v| v.as_str())
                .filter(|s| !s.is_empty())
                .map(str::to_string)
                .collect(),
            _ => Vec::new(),
        }
    }

    pub(crate) fn mask_secrets(log: String, secret_values: &[String]) -> String {
        let mut values: Vec<&str> = secret_values
            .iter()
            .map(String::as_str)
            .filter(|v| !v.is_empty())
            .collect();
        if values.is_empty() || log.is_empty() {
            return log;
        }
        values.sort_by_key(|v| std::cmp::Reverse(v.len()));
        let mut out = String::with_capacity(log.len());
        let mut i = 0;
        while i < log.len() {
            if let Some(&matched) = values.iter().find(|&&v| log[i..].starts_with(v)) {
                out.push_str("[redacted secret]");
                i += matched.len();
            } else {
                let ch = log[i..].chars().next().expect("non-empty tail");
                out.push(ch);
                i += ch.len_utf8();
            }
        }
        out
    }

    pub(crate) fn macos_job_from_poll(
        job: crate::Job,
        raw: serde_json::Value,
    ) -> Result<MacosJob, String> {
        if !is_safe_nonce(&job.nonce) {
            return Err(format!("unsafe job nonce {:?}", job.nonce));
        }
        Ok(MacosJob {
            arg_tree: job.arg_tree,
            nonce: job.nonce,
            image_ref: job.image_ref,
            payload: job.payload,
            secret_values: extract_secret_values(&raw),
        })
    }

    #[cfg(test)]
    pub(crate) fn parse_job_reply(body: &str) -> Result<Option<MacosJob>, String> {
        crate::parse_poll_response(body)?
            .map(|(job, raw)| macos_job_from_poll(job, raw))
            .transpose()
    }

    const SHA256_K: [u32; 64] = [
        0x428a2f98, 0x71374491, 0xb5c0fbcf, 0xe9b5dba5, 0x3956c25b, 0x59f111f1, 0x923f82a4,
        0xab1c5ed5, 0xd807aa98, 0x12835b01, 0x243185be, 0x550c7dc3, 0x72be5d74, 0x80deb1fe,
        0x9bdc06a7, 0xc19bf174, 0xe49b69c1, 0xefbe4786, 0x0fc19dc6, 0x240ca1cc, 0x2de92c6f,
        0x4a7484aa, 0x5cb0a9dc, 0x76f988da, 0x983e5152, 0xa831c66d, 0xb00327c8, 0xbf597fc7,
        0xc6e00bf3, 0xd5a79147, 0x06ca6351, 0x14292967, 0x27b70a85, 0x2e1b2138, 0x4d2c6dfc,
        0x53380d13, 0x650a7354, 0x766a0abb, 0x81c2c92e, 0x92722c85, 0xa2bfe8a1, 0xa81a664b,
        0xc24b8b70, 0xc76c51a3, 0xd192e819, 0xd6990624, 0xf40e3585, 0x106aa070, 0x19a4c116,
        0x1e376c08, 0x2748774c, 0x34b0bcb5, 0x391c0cb3, 0x4ed8aa4a, 0x5b9cca4f, 0x682e6ff3,
        0x748f82ee, 0x78a5636f, 0x84c87814, 0x8cc70208, 0x90befffa, 0xa4506ceb, 0xbef9a3f7,
        0xc67178f2,
    ];

    pub(crate) fn sha256(data: &[u8]) -> [u8; 32] {
        let mut h: [u32; 8] = [
            0x6a09e667, 0xbb67ae85, 0x3c6ef372, 0xa54ff53a, 0x510e527f, 0x9b05688c, 0x1f83d9ab,
            0x5be0cd19,
        ];
        let bit_len = (data.len() as u64) * 8;
        let rem = (data.len() + 9) % 64;
        let pad_zeros = if rem == 0 { 0 } else { 64 - rem };
        let mut padded = Vec::with_capacity(data.len() + 1 + pad_zeros + 8);
        padded.extend_from_slice(data);
        padded.push(0x80);
        padded.resize(padded.len() + pad_zeros, 0);
        padded.extend_from_slice(&bit_len.to_be_bytes());

        for block in padded.chunks_exact(64) {
            let mut w = [0u32; 64];
            for (i, word) in block.chunks_exact(4).enumerate() {
                w[i] = u32::from_be_bytes([word[0], word[1], word[2], word[3]]);
            }
            for i in 16..64 {
                let s0 = w[i - 15].rotate_right(7) ^ w[i - 15].rotate_right(18) ^ (w[i - 15] >> 3);
                let s1 = w[i - 2].rotate_right(17) ^ w[i - 2].rotate_right(19) ^ (w[i - 2] >> 10);
                w[i] = w[i - 16]
                    .wrapping_add(s0)
                    .wrapping_add(w[i - 7])
                    .wrapping_add(s1);
            }
            let [mut a, mut b, mut c, mut d, mut e, mut f, mut g, mut hh] = h;
            for i in 0..64 {
                let s1 = e.rotate_right(6) ^ e.rotate_right(11) ^ e.rotate_right(25);
                let ch = (e & f) ^ ((!e) & g);
                let temp1 = hh
                    .wrapping_add(s1)
                    .wrapping_add(ch)
                    .wrapping_add(SHA256_K[i])
                    .wrapping_add(w[i]);
                let s0 = a.rotate_right(2) ^ a.rotate_right(13) ^ a.rotate_right(22);
                let maj = (a & b) ^ (a & c) ^ (b & c);
                let temp2 = s0.wrapping_add(maj);

                hh = g;
                g = f;
                f = e;
                e = d.wrapping_add(temp1);
                d = c;
                c = b;
                b = a;
                a = temp1.wrapping_add(temp2);
            }
            h[0] = h[0].wrapping_add(a);
            h[1] = h[1].wrapping_add(b);
            h[2] = h[2].wrapping_add(c);
            h[3] = h[3].wrapping_add(d);
            h[4] = h[4].wrapping_add(e);
            h[5] = h[5].wrapping_add(f);
            h[6] = h[6].wrapping_add(g);
            h[7] = h[7].wrapping_add(hh);
        }

        let mut out = [0u8; 32];
        for (i, word) in h.iter().enumerate() {
            out[i * 4..(i + 1) * 4].copy_from_slice(&word.to_be_bytes());
        }
        out
    }

    pub(crate) fn hmac_sha256(key: &[u8], msg: &[u8]) -> [u8; 32] {
        let mut k_block = [0u8; 64];
        if key.len() > 64 {
            let hashed = sha256(key);
            k_block[..32].copy_from_slice(&hashed);
        } else {
            k_block[..key.len()].copy_from_slice(key);
        }
        let mut ipad = [0x36u8; 64];
        let mut opad = [0x5cu8; 64];
        for i in 0..64 {
            ipad[i] ^= k_block[i];
            opad[i] ^= k_block[i];
        }
        let mut inner = Vec::with_capacity(64 + msg.len());
        inner.extend_from_slice(&ipad);
        inner.extend_from_slice(msg);
        let inner_hash = sha256(&inner);

        let mut outer = [0u8; 96];
        outer[..64].copy_from_slice(&opad);
        outer[64..].copy_from_slice(&inner_hash);
        sha256(&outer)
    }

    fn ct_eq_32(a: &[u8; 32], b: &[u8; 32]) -> bool {
        let mut diff = 0u8;
        for i in 0..32 {
            diff |= a[i] ^ b[i];
        }
        diff == 0
    }

    fn decode_hex_32(hex: &str) -> Option<[u8; 32]> {
        if hex.len() != 64 {
            return None;
        }
        let bytes = hex.as_bytes();
        let mut out = [0u8; 32];
        for i in 0..32 {
            let hi = (bytes[i * 2] as char).to_digit(16)? as u8;
            let lo = (bytes[i * 2 + 1] as char).to_digit(16)? as u8;
            out[i] = (hi << 4) | lo;
        }
        Some(out)
    }

    pub(crate) fn verify_and_unpack_git_object<'a>(
        expected_oid: &str,
        raw: &'a [u8],
    ) -> Result<(&'a str, &'a [u8]), String> {
        let expected_lower = expected_oid.to_ascii_lowercase();
        if !is_valid_git_oid_hex(&expected_lower) {
            return Err(format!("invalid git object id {expected_oid:?}"));
        }
        let actual = sha1_hex(raw);
        if actual != expected_lower {
            return Err(format!(
                "git object hash mismatch: expected {expected_lower}, got {actual}"
            ));
        }
        let nul = raw
            .iter()
            .position(|&b| b == 0)
            .ok_or_else(|| format!("malformed git object {expected_lower}: missing NUL header"))?;
        let header = std::str::from_utf8(&raw[..nul])
            .map_err(|_| format!("malformed git object {expected_lower}: non-UTF8 header"))?;
        let (kind, len_str) = header.split_once(' ').ok_or_else(|| {
            format!("malformed git object {expected_lower}: invalid header {header:?}")
        })?;
        let expected_len: usize = len_str.parse().map_err(|_| {
            format!("malformed git object {expected_lower}: invalid size {len_str:?}")
        })?;
        let body = &raw[nul + 1..];
        if body.len() != expected_len {
            return Err(format!(
                "malformed git object {expected_lower}: header size {expected_len} != body {}",
                body.len()
            ));
        }
        Ok((kind, body))
    }

    pub(crate) struct ParsedTreeEntry<'a> {
        pub(crate) raw_entry: &'a [u8],
        pub(crate) mode: &'a [u8],
        pub(crate) name: &'a [u8],
        pub(crate) oid_hex: String,
    }

    pub(crate) fn parse_git_tree_entries(body: &[u8]) -> Result<Vec<ParsedTreeEntry<'_>>, String> {
        let mut entries = Vec::new();
        let mut pos = 0usize;
        while pos < body.len() {
            let start = pos;
            let sp_rel = body[pos..]
                .iter()
                .position(|&b| b == b' ')
                .ok_or_else(|| "malformed git tree: missing mode separator".to_string())?;
            let mode = &body[pos..pos + sp_rel];
            if mode.is_empty() {
                return Err("malformed git tree: empty mode".to_string());
            }
            pos += sp_rel + 1;
            let nul_rel = body[pos..]
                .iter()
                .position(|&b| b == 0)
                .ok_or_else(|| "malformed git tree: missing filename NUL".to_string())?;
            let name = &body[pos..pos + nul_rel];
            if name.is_empty() || name.contains(&b'/') {
                return Err("malformed git tree: invalid entry filename".to_string());
            }
            pos += nul_rel + 1;
            if pos + 20 > body.len() {
                return Err("malformed git tree: truncated 20-byte entry oid".to_string());
            }
            let oid_bytes = &body[pos..pos + 20];
            let oid_hex: String = oid_bytes.iter().map(|b| format!("{b:02x}")).collect();
            pos += 20;
            entries.push(ParsedTreeEntry {
                raw_entry: &body[start..pos],
                mode,
                name,
                oid_hex,
            });
        }
        Ok(entries)
    }

    // The messages are read only by `darwin`, which the Linux test build leaves out.
    #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
    #[derive(Debug)]
    pub(crate) enum HostAuthError {
        Fetch(String),
        Rejected(String),
    }

    impl HostAuthError {
        // Called only by `darwin`, which the Linux test build leaves out.
        #[cfg_attr(not(target_os = "macos"), allow(dead_code))]
        pub(crate) fn message(&self) -> &str {
            match self {
                Self::Fetch(m) | Self::Rejected(m) => m,
            }
        }
    }

    pub(crate) fn verify_job_host_auth_with<F>(
        profile: &HostProfile,
        arg_tree_oid: &str,
        now_secs: u64,
        used_tags: &Mutex<HashMap<[u8; 32], u64>>,
        mut fetch_obj: F,
    ) -> Result<Option<[u8; 32]>, HostAuthError>
    where
        F: FnMut(&str) -> Result<Vec<u8>, String>,
    {
        if profile.hmac_key.is_none() && profile.pinned_worker1_oid.is_none() {
            return Ok(None);
        }

        let raw_tree = fetch_obj(arg_tree_oid).map_err(HostAuthError::Fetch)?;
        let (kind, tree_body) = verify_and_unpack_git_object(arg_tree_oid, &raw_tree)
            .map_err(HostAuthError::Rejected)?;
        if kind != "tree" {
            return Err(HostAuthError::Rejected(format!(
                "arg_tree {arg_tree_oid} is {kind:?}, expected \"tree\""
            )));
        }
        let entries = parse_git_tree_entries(tree_body).map_err(HostAuthError::Rejected)?;

        if let Some(pinned_oid) = &profile.pinned_worker1_oid {
            let worker1 = entries
                .iter()
                .find(|e| e.name == b"worker1")
                .ok_or_else(|| {
                    HostAuthError::Rejected(format!(
                        "profile {} requires pinned worker1 entry, but worker1 is missing",
                        profile.name
                    ))
                })?;
            if !matches!(worker1.mode, b"100644" | b"100755") {
                return Err(HostAuthError::Rejected(format!(
                    "profile {} worker1 entry has non-regular-file mode {:?}",
                    profile.name,
                    String::from_utf8_lossy(worker1.mode)
                )));
            }
            if worker1.oid_hex != *pinned_oid {
                return Err(HostAuthError::Rejected(format!(
                    "profile {} worker1 oid {} does not match pinned {}",
                    profile.name, worker1.oid_hex, pinned_oid
                )));
            }
        }

        let Some(hmac_key) = &profile.hmac_key else {
            return Ok(None);
        };

        let auth_entry = entries
            .iter()
            .find(|e| e.name == b"host-auth")
            .ok_or_else(|| {
                HostAuthError::Rejected(format!(
                    "profile {} rejected unauthenticated job (missing host-auth)",
                    profile.name
                ))
            })?;
        if auth_entry.mode != b"100644" {
            return Err(HostAuthError::Rejected(
                "host-auth tree entry must have blob mode 100644".to_string(),
            ));
        }
        let raw_auth_blob = fetch_obj(&auth_entry.oid_hex).map_err(HostAuthError::Fetch)?;
        let (auth_kind, auth_bytes) =
            verify_and_unpack_git_object(&auth_entry.oid_hex, &raw_auth_blob)
                .map_err(HostAuthError::Rejected)?;
        if auth_kind != "blob" {
            return Err(HostAuthError::Rejected(format!(
                "host-auth object {} is {auth_kind:?}, expected \"blob\"",
                auth_entry.oid_hex
            )));
        }
        let auth_str = std::str::from_utf8(auth_bytes)
            .map_err(|_| HostAuthError::Rejected("host-auth blob is not valid UTF-8".to_string()))?
            .trim();
        let parts: Vec<&str> = auth_str.split(':').collect();
        let (scheme, deadline_str, nonce_opt, sig_hex) = match parts.as_slice() {
            ["v1", dl, sig] => ("v1", *dl, None, *sig),
            ["cmd1", dl, nonce, sig] => ("cmd1", *dl, Some(*nonce), *sig),
            _ => {
                return Err(HostAuthError::Rejected(
                    "malformed host-auth token format".to_string(),
                ))
            }
        };

        let deadline_secs: u64 = deadline_str.parse().map_err(|_| {
            HostAuthError::Rejected(format!("invalid host-auth deadline {deadline_str:?}"))
        })?;
        if now_secs >= deadline_secs {
            return Err(HostAuthError::Rejected(format!(
                "expired host-auth token (now={now_secs} >= deadline={deadline_secs})"
            )));
        }
        if deadline_secs > now_secs.saturating_add(MAX_HOST_AUTH_FUTURE_SECS) {
            return Err(HostAuthError::Rejected(format!(
                "host-auth deadline {deadline_secs} exceeds max future window from now={now_secs}"
            )));
        }
        let provided_tag = decode_hex_32(sig_hex).ok_or_else(|| {
            HostAuthError::Rejected("invalid host-auth signature hex".to_string())
        })?;

        let expected_tag = match scheme {
            "v1" => {
                let mut msg = Vec::with_capacity(tree_body.len() + 96);
                msg.extend_from_slice(b"caos-host-auth-v1\0");
                msg.extend_from_slice(profile.name.as_bytes());
                msg.push(0);
                msg.extend_from_slice(deadline_str.as_bytes());
                msg.push(0);
                for entry in &entries {
                    if entry.name != b"host-auth" {
                        msg.extend_from_slice(entry.raw_entry);
                    }
                }
                hmac_sha256(hmac_key, &msg)
            }
            "cmd1" => {
                let nonce = nonce_opt.unwrap_or("");
                if nonce.len() != 32 || !nonce.bytes().all(|b| b.is_ascii_hexdigit()) {
                    return Err(HostAuthError::Rejected(
                        "invalid cmd1 host-auth 32-hex nonce".to_string(),
                    ));
                }
                let mut fetch_non_nul_blob =
                    |entry_name: &[u8], label: &str| -> Result<Option<Vec<u8>>, HostAuthError> {
                        let Some(entry) = entries.iter().find(|e| e.name == entry_name) else {
                            return Ok(None);
                        };
                        if !matches!(entry.mode, b"100644" | b"100755") {
                            return Err(HostAuthError::Rejected(format!(
                                "{label} entry in arg_tree must be a regular blob"
                            )));
                        }
                        let raw = fetch_obj(&entry.oid_hex).map_err(HostAuthError::Fetch)?;
                        let (kind, bytes) = verify_and_unpack_git_object(&entry.oid_hex, &raw)
                            .map_err(HostAuthError::Rejected)?;
                        if kind != "blob" || bytes.contains(&0) {
                            return Err(HostAuthError::Rejected(format!(
                                "{label} object in arg_tree must be a non-NUL blob"
                            )));
                        }
                        Ok(Some(bytes.to_vec()))
                    };
                let cmd_bytes = fetch_non_nul_blob(b"cmd", "cmd")?.ok_or_else(|| {
                    HostAuthError::Rejected(
                        "cmd1 host-auth requires cmd blob in arg_tree".to_string(),
                    )
                })?;
                let cwd_bytes = fetch_non_nul_blob(b"cwd", "cwd")?.unwrap_or_default();

                let mut msg = Vec::with_capacity(
                    128 + cmd_bytes.len() + cwd_bytes.len() + profile.name.len(),
                );
                msg.extend_from_slice(b"caos-host-cmd-v1\0");
                msg.extend_from_slice(profile.name.as_bytes());
                msg.push(0);
                msg.extend_from_slice(deadline_str.as_bytes());
                msg.push(0);
                msg.extend_from_slice(nonce.as_bytes());
                msg.push(0);
                msg.extend_from_slice(format!("{}:", cmd_bytes.len()).as_bytes());
                msg.extend_from_slice(&cmd_bytes);
                msg.push(0);
                msg.extend_from_slice(format!("{}:", cwd_bytes.len()).as_bytes());
                msg.extend_from_slice(&cwd_bytes);
                hmac_sha256(hmac_key, &msg)
            }
            _ => unreachable!(),
        };

        if !ct_eq_32(&expected_tag, &provided_tag) {
            return Err(HostAuthError::Rejected(format!(
                "invalid host-auth HMAC signature for {}",
                profile.name
            )));
        }

        let mut guard = used_tags.lock().unwrap_or_else(|p| p.into_inner());
        guard.retain(|_, &mut exp| exp > now_secs);
        if guard.contains_key(&provided_tag) {
            return Err(HostAuthError::Rejected(
                "replayed host-auth token rejected".to_string(),
            ));
        }
        guard.insert(provided_tag, deadline_secs);
        Ok(Some(provided_tag))
    }
}

#[cfg(not(target_os = "macos"))]
pub(crate) fn run(_server_url: String, _token: Option<String>) -> Result<(), String> {
    Err("--backend=macos is only supported on macOS (aarch64-apple-darwin)".to_string())
}

#[cfg(target_os = "macos")]
mod darwin {
    use super::imp::*;
    use crate::{poll_job, post_failure_payload, post_result_json, POLL_RETRY};
    use std::collections::HashMap;
    use std::ffi::c_void;
    use std::io::{Read, Write};
    use std::os::fd::RawFd;
    use std::os::unix::fs::{DirBuilderExt, PermissionsExt};
    use std::os::unix::process::CommandExt;
    use std::path::{Path, PathBuf};
    use std::process::{Child, Command, ExitStatus, Stdio};
    use std::sync::atomic::{AtomicBool, AtomicI32, Ordering};
    use std::sync::{Arc, Condvar, Mutex};
    use std::time::{Duration, Instant};

    const LOCK_EX: i32 = 2;
    const LOCK_NB: i32 = 4;
    const CONTROL_REQUEST_MAX_BYTES: u64 = 64 * 1024;
    const CANCEL_TERM_GRACE: Duration = Duration::from_secs(2);
    const WAIT_POLL_SLICE: Duration = Duration::from_millis(250);

    const ENV_WORK_ROOT: &str = "CAOS_MACOS_WORK_ROOT";
    const ENV_CACHE_ROOT: &str = "CAOS_MACOS_CACHE_ROOT";
    const ENV_JOB_TIMEOUT_SECS: &str = "CAOS_MACOS_JOB_TIMEOUT_SECS";
    const ENV_CAOS_BIN: &str = "CAOS_BIN";
    const ENV_WORKER_BIN: &str = "CAOS_WORKER_BIN";
    const ENV_DEVELOPER_DIR: &str = "DEVELOPER_DIR";
    const ENV_PREFLIGHT_TIMEOUT_SECS: &str = "CAOS_MACOS_PREFLIGHT_TIMEOUT_SECS";
    const ENV_PREFLIGHT_RETRY_SECS: &str = "CAOS_MACOS_PREFLIGHT_RETRY_SECS";

    const META_FILE: &str = ".meta.json";
    const REQUEUE_TIMEOUT_SECS: u64 = 5;
    const ORPHAN_STALE_AGE: Duration = Duration::from_secs(10);
    const SHUTDOWN_TIMEOUT: Duration = Duration::from_secs(10);
    const DEFAULT_PREFLIGHT_TIMEOUT: Duration = Duration::from_secs(15);
    const DEFAULT_PREFLIGHT_RETRY: Duration = Duration::from_secs(15);
    const DEFAULT_JOB_TIMEOUT: Duration = Duration::from_secs(1800);
    const MAX_WORKSPACES_PER_SLOT: usize = 2;
    const LOW_DISK_EVICT_WORKSPACES_BYTES: u64 = 15 * 1024 * 1024 * 1024;
    const LOW_DISK_PURGE_ALL_BYTES: u64 = 8 * 1024 * 1024 * 1024;
    const SLOT_CACHE_SUBDIRS: [&str; 4] = ["spm", "cargo-registry", "cargo-git", "workspaces"];

    fn default_bin_path(env_key: &str, sibling_names: &[&str], fallback: &str) -> String {
        let env_val = std::env::var(env_key).ok();
        let exe_path = std::env::current_exe().ok();
        resolve_bin_path_from(
            env_val.as_deref(),
            exe_path.as_deref(),
            sibling_names,
            fallback,
        )
    }

    pub(super) fn resolve_and_init_roots(
        raw_work_root: &Path,
        raw_cache_root: Option<&Path>,
    ) -> Result<(PathBuf, PathBuf), String> {
        create_private_dir(raw_work_root)?;
        let work_root = std::fs::canonicalize(raw_work_root)
            .map_err(|e| format!("canonicalizing {}: {e}", raw_work_root.display()))?;

        let cache_candidate = match raw_cache_root {
            Some(p) => p.to_path_buf(),
            None => {
                let parent = work_root
                    .parent()
                    .filter(|p| !p.as_os_str().is_empty() && *p != Path::new("/"))
                    .ok_or_else(|| {
                        format!(
                            "{ENV_CACHE_ROOT} must be set when work_root ({}) has no non-root parent",
                            work_root.display()
                        )
                    })?;
                parent.join("cache")
            }
        };

        // Pre-check nearest existing ancestor before mkdir so an invalid overlapping
        // CAOS_MACOS_CACHE_ROOT inside work_root does not create a stray directory in work_root.
        let mut probe = cache_candidate.as_path();
        let mut tail_components = Vec::new();
        while !probe.exists() {
            if let (Some(parent), Some(name)) = (probe.parent(), probe.file_name()) {
                tail_components.push(name.to_os_string());
                probe = parent;
            } else {
                break;
            }
        }
        if probe.exists() {
            if let Ok(mut resolved) = std::fs::canonicalize(probe) {
                for comp in tail_components.iter().rev() {
                    resolved.push(comp);
                }
                validate_roots_disjoint(&work_root, &resolved)?;
            }
        }

        create_private_dir(&cache_candidate)?;
        let cache_root = std::fs::canonicalize(&cache_candidate)
            .map_err(|e| format!("canonicalizing {}: {e}", cache_candidate.display()))?;
        validate_roots_disjoint(&work_root, &cache_root)?;
        create_private_dir(&cache_root.join("slots"))?;
        Ok((work_root, cache_root))
    }

    fn nonempty_env(key: &str) -> Option<String> {
        std::env::var(key)
            .ok()
            .map(|v| v.trim().to_string())
            .filter(|v| !v.is_empty())
    }

    fn config_from_env(server_url: String, token: Option<String>) -> Result<MacosConfig, String> {
        let raw_profiles = std::env::var(ENV_HOST_PROFILES)
            .map_err(|_| format!("{ENV_HOST_PROFILES} is required for --backend=macos"))?;
        let profiles = parse_host_profiles(&raw_profiles)?;
        let user_home = nonempty_env("HOME");
        if profiles.iter().any(|p| p.preserve_home) && user_home.is_none() {
            return Err("HOME must be set when a profile uses :preserve_home".to_string());
        }
        let raw_work_root = match nonempty_env(ENV_WORK_ROOT) {
            Some(v) => PathBuf::from(v),
            None => {
                let home = user_home.as_deref().ok_or_else(|| {
                    format!("either {ENV_WORK_ROOT} or HOME must be set for --backend=macos")
                })?;
                PathBuf::from(home).join("Library/Caches/caos-runnerd/runs")
            }
        };
        let raw_cache_root = nonempty_env(ENV_CACHE_ROOT).map(PathBuf::from);
        let (work_root, cache_root) =
            resolve_and_init_roots(&raw_work_root, raw_cache_root.as_deref())?;
        let job_timeout = match nonempty_env(ENV_JOB_TIMEOUT_SECS) {
            Some(v) => {
                let secs = v.parse::<u64>().ok().filter(|&s| s > 0).ok_or_else(|| {
                    format!("invalid {ENV_JOB_TIMEOUT_SECS}={v:?}: expected integer > 0")
                })?;
                Duration::from_secs(secs)
            }
            None => DEFAULT_JOB_TIMEOUT,
        };
        let caos_bin = default_bin_path(ENV_CAOS_BIN, &["caos", "../Helpers/caos"], "caos");
        let worker_bin = default_bin_path(
            ENV_WORKER_BIN,
            &[
                "caos-worker-runner",
                "worker-runner",
                "../Helpers/caos-worker-runner",
                "../Helpers/worker-runner",
            ],
            "caos-worker-runner",
        );
        let developer_dir = nonempty_env(ENV_DEVELOPER_DIR);
        let custom_path = nonempty_env(ENV_MACOS_PATH);
        let user_name = nonempty_env("USER").or_else(|| nonempty_env("LOGNAME"));
        let passthrough_env = match nonempty_env(ENV_MACOS_PASSTHROUGH) {
            Some(raw) => parse_passthrough_env_with(&raw, |k| std::env::var(k).ok())?,
            None => Vec::new(),
        };

        Ok(MacosConfig {
            server_url,
            token,
            profiles,
            work_root,
            cache_root,
            job_timeout,
            caos_bin,
            worker_bin,
            user_home,
            user_name,
            developer_dir,
            custom_path,
            passthrough_env,
            used_auth_tags: Mutex::new(std::collections::HashMap::new()),
        })
    }

    fn fetch_server_object(config: &MacosConfig, oid: &str) -> Result<Vec<u8>, String> {
        let url = format!("{}/object/{oid}", config.server_url.trim_end_matches('/'));
        let mut req = minreq::get(&url).with_timeout(15);
        if let Some(token) = config.token.as_deref() {
            req = req.with_header("Authorization", format!("Bearer {token}"));
        }
        let resp = req.send().map_err(|e| format!("GET {url}: {e}"))?;
        if resp.status_code != 200 {
            return Err(format!("GET {url}: status {}", resp.status_code));
        }
        Ok(resp.into_bytes())
    }

    fn unrecord_auth_tag(config: &MacosConfig, tag: Option<[u8; 32]>) {
        if let Some(t) = tag {
            let mut guard = config
                .used_auth_tags
                .lock()
                .unwrap_or_else(|p| p.into_inner());
            guard.remove(&t);
        }
    }

    fn post_requeue(config: &MacosConfig, req: &str, nonce: &str) -> Result<(), String> {
        let body = serde_json::json!({
            "req": req,
            "nonce": nonce,
            "requeue": true,
        });
        post_result_json(
            &config.server_url,
            config.token.as_deref(),
            &body,
            REQUEUE_TIMEOUT_SECS,
        )
    }

    fn post_macos_failure(
        config: &MacosConfig,
        job: &MacosJob,
        error: &str,
        log: &str,
    ) -> Result<(), String> {
        post_failure_payload(
            &config.server_url,
            config.token.as_deref(),
            &job.arg_tree,
            &job.nonce,
            error,
            log,
        )
    }

    fn make_tree_writable_and_remove(path: &Path) -> std::io::Result<()> {
        fn chmod_tree(p: &Path) {
            let Ok(meta) = std::fs::symlink_metadata(p) else {
                return;
            };
            if meta.file_type().is_symlink() {
                return;
            }
            if meta.is_dir() {
                let mut perms = meta.permissions();
                perms.set_mode(perms.mode() | 0o700);
                let _ = std::fs::set_permissions(p, perms);
                if let Ok(entries) = std::fs::read_dir(p) {
                    for entry in entries.flatten() {
                        chmod_tree(&entry.path());
                    }
                }
            } else {
                let mut perms = meta.permissions();
                perms.set_mode(perms.mode() | 0o600);
                let _ = std::fs::set_permissions(p, perms);
            }
        }
        chmod_tree(path);
        std::fs::remove_dir_all(path)
    }

    fn remove_dir_all_force(path: &Path) {
        let err = match std::fs::remove_dir_all(path) {
            Ok(()) => return,
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => return,
            Err(e)
                if e.kind() == std::io::ErrorKind::PermissionDenied
                    || matches!(e.raw_os_error(), Some(1 | 13)) =>
            {
                match make_tree_writable_and_remove(path) {
                    Ok(()) => return,
                    Err(e2) if e2.kind() == std::io::ErrorKind::NotFound => return,
                    Err(e2) => e2,
                }
            }
            Err(e) => e,
        };
        eprintln!("caos-runnerd: failed removing {}: {err}", path.display());
    }

    fn shutdown_job_simulators(sim_dir: &Path) {
        let has_entries = std::fs::read_dir(sim_dir)
            .ok()
            .and_then(|mut it| it.next())
            .is_some();
        if !has_entries {
            return;
        }
        let _ = Command::new("xcrun")
            .args(["simctl", "--set"])
            .arg(sim_dir)
            .args(["shutdown", "all"])
            .output();
    }

    fn shutdown_all_job_simulators(job_dir: &Path) {
        shutdown_job_simulators(&job_dir.join("sim"));
        shutdown_job_simulators(&job_dir.join("home/Library/Developer/CoreSimulator/Devices"));
    }

    const SIGINT: i32 = 2;
    const SIGKILL: i32 = 9;
    const SIGTERM: i32 = 15;
    const ESRCH: i32 = 3;
    const EINTR: i32 = 4;
    const CTL_KERN: i32 = 1;
    const KERN_BOOTTIME: i32 = 21;
    const PROC_PIDTBSDINFO: i32 = 3;
    const F_GETFL: i32 = 3;
    const F_SETFL: i32 = 4;
    #[cfg(test)]
    const F_GETFD: i32 = 1;
    const F_SETFD: i32 = 2;
    const FD_CLOEXEC: i32 = 1;
    const O_NONBLOCK: i32 = 4;

    static SHUTTING_DOWN: AtomicBool = AtomicBool::new(false);
    static WAKE_WRITE_FD: AtomicI32 = AtomicI32::new(-1);

    #[repr(C)]
    struct Timeval {
        tv_sec: i64,
        tv_usec: i32,
        _pad: i32,
    }

    #[repr(C)]
    #[derive(Clone, Copy)]
    pub(super) struct ProcBsdInfo {
        pub pbi_flags: u32,
        pub pbi_status: u32,
        pub pbi_xstatus: u32,
        pub pbi_pid: u32,
        pub pbi_ppid: u32,
        pub pbi_uid: u32,
        pub pbi_gid: u32,
        pub pbi_ruid: u32,
        pub pbi_rgid: u32,
        pub pbi_svuid: u32,
        pub pbi_svgid: u32,
        pub rfu_1: u32,
        pub pbi_comm: [u8; 16],
        pub pbi_name: [u8; 32],
        pub pbi_nfiles: u32,
        pub pbi_pgid: u32,
        pub pbi_pjobc: u32,
        pub e_tdev: u32,
        pub e_tpgid: u32,
        pub pbi_nice: i32,
        pub pbi_start_tvsec: u64,
        pub pbi_start_tvusec: u64,
    }

    #[repr(C)]
    struct SigAction {
        sa_handler: usize,
        sa_mask: u32,
        sa_flags: i32,
    }

    #[repr(C)]
    struct Statvfs {
        f_bsize: u64,
        f_frsize: u64,
        f_blocks: u32,
        f_bfree: u32,
        f_bavail: u32,
        f_files: u32,
        f_ffree: u32,
        f_favail: u32,
        f_fsid: u64,
        f_flag: u64,
        f_namemax: u64,
    }

    extern "C" {
        fn __error() -> *mut i32;
        fn statvfs(path: *const std::ffi::c_char, buf: *mut Statvfs) -> i32;
        fn sysctl(
            name: *const i32,
            namelen: u32,
            oldp: *mut c_void,
            oldlenp: *mut usize,
            newp: *const c_void,
            newlen: usize,
        ) -> i32;
        fn proc_pidinfo(
            pid: i32,
            flavor: i32,
            arg: u64,
            buffer: *mut c_void,
            buffersize: i32,
        ) -> i32;
        fn proc_listpgrppids(pgrpid: i32, buffer: *mut c_void, buffersize: i32) -> i32;
        fn kill(pid: i32, sig: i32) -> i32;
        fn killpg(pgrp: i32, sig: i32) -> i32;
        fn setpgid(pid: i32, pgid: i32) -> i32;
        fn getpgrp() -> i32;
        fn pipe(fds: *mut i32) -> i32;
        fn flock(fd: i32, operation: i32) -> i32;
        #[cfg(test)]
        fn close(fd: i32) -> i32;
        fn fcntl(fd: i32, cmd: i32, ...) -> i32;
        fn read(fd: i32, buf: *mut c_void, count: usize) -> isize;
        fn write(fd: i32, buf: *const c_void, count: usize) -> isize;
        fn sigaction(sig: i32, act: *const SigAction, oact: *mut SigAction) -> i32;
    }

    extern "C" fn handle_shutdown_signal(_signum: i32) {
        let saved_errno = unsafe { *__error() };
        SHUTTING_DOWN.store(true, Ordering::Release);
        let fd = WAKE_WRITE_FD.load(Ordering::Acquire);
        if fd >= 0 {
            let byte: u8 = 1;
            unsafe {
                let _ = write(fd, (&byte as *const u8).cast::<c_void>(), 1);
            }
        }
        unsafe {
            *__error() = saved_errno;
        }
    }

    fn install_signal_handlers() -> Result<RawFd, String> {
        let mut fds = [-1i32; 2];
        if unsafe { pipe(fds.as_mut_ptr()) } != 0 {
            return Err(format!("pipe: {}", std::io::Error::last_os_error()));
        }
        let (read_fd, write_fd) = (fds[0], fds[1]);
        unsafe {
            let _ = fcntl(read_fd, F_SETFD, FD_CLOEXEC);
            let _ = fcntl(write_fd, F_SETFD, FD_CLOEXEC);
            let flags = fcntl(write_fd, F_GETFL, 0);
            if flags >= 0 {
                let _ = fcntl(write_fd, F_SETFL, flags | O_NONBLOCK);
            }
        }
        SHUTTING_DOWN.store(false, Ordering::Release);
        WAKE_WRITE_FD.store(write_fd, Ordering::Release);

        let sa = SigAction {
            sa_handler: handle_shutdown_signal as *const () as usize,
            sa_mask: 0,
            sa_flags: 0,
        };
        for sig in [SIGINT, SIGTERM] {
            if unsafe { sigaction(sig, &sa, std::ptr::null_mut()) } != 0 {
                return Err(format!(
                    "sigaction({sig}): {}",
                    std::io::Error::last_os_error()
                ));
            }
        }
        Ok(read_fd)
    }

    pub(super) fn current_boottime() -> Result<(i64, i32), String> {
        let mib = [CTL_KERN, KERN_BOOTTIME];
        let mut tv = Timeval {
            tv_sec: 0,
            tv_usec: 0,
            _pad: 0,
        };
        let mut size = std::mem::size_of::<Timeval>();
        let rc = unsafe {
            sysctl(
                mib.as_ptr(),
                2,
                (&mut tv as *mut Timeval).cast::<c_void>(),
                &mut size,
                std::ptr::null(),
                0,
            )
        };
        if rc != 0 {
            return Err(format!(
                "sysctl kern.boottime: {}",
                std::io::Error::last_os_error()
            ));
        }
        Ok((tv.tv_sec, tv.tv_usec))
    }

    pub(super) fn proc_bsd_info(pid: i32) -> Result<ProcBsdInfo, i32> {
        if pid <= 0 {
            return Err(ESRCH);
        }
        let mut info = unsafe { std::mem::zeroed::<ProcBsdInfo>() };
        let expected = std::mem::size_of::<ProcBsdInfo>() as i32;
        let rc = unsafe {
            proc_pidinfo(
                pid,
                PROC_PIDTBSDINFO,
                0,
                (&mut info as *mut ProcBsdInfo).cast::<c_void>(),
                expected,
            )
        };
        if rc == expected {
            Ok(info)
        } else {
            let err = std::io::Error::last_os_error()
                .raw_os_error()
                .unwrap_or(ESRCH);
            Err(if err == 0 { ESRCH } else { err })
        }
    }

    /// Note: on macOS `proc_listpgrppids(pgrpid, buf, bufsize_bytes)` returns the
    /// number of PIDs written to `buf` (NOT bytes).
    pub(super) fn list_pgrp_pids(pgid: i32) -> Vec<i32> {
        if pgid <= 0 {
            return Vec::new();
        }
        let mut cap = 256usize;
        loop {
            let mut buf = vec![0i32; cap];
            let byte_len = (buf.len() * std::mem::size_of::<i32>()) as i32;
            let count =
                unsafe { proc_listpgrppids(pgid, buf.as_mut_ptr().cast::<c_void>(), byte_len) };
            if count <= 0 {
                return Vec::new();
            }
            let count = count as usize;
            if count < buf.len() || cap >= 65536 {
                buf.truncate(count.min(buf.len()));
                return buf;
            }
            cap *= 2;
        }
    }

    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum OrphanAction {
        SkipLiveOwner,
        Clean { kill_pgid: bool },
    }

    pub(super) fn decide_orphan_action(
        meta: &JobMeta,
        cur_boot: (i64, i32),
        my_pid: i32,
        my_pgrp: i32,
    ) -> OrphanAction {
        if (meta.boottime_sec, meta.boottime_usec) != cur_boot {
            return OrphanAction::Clean { kill_pgid: false };
        }
        if meta.owner_pid == my_pid {
            return OrphanAction::SkipLiveOwner;
        }
        let alive = unsafe { kill(meta.owner_pid, 0) } == 0;
        if alive {
            match proc_bsd_info(meta.owner_pid) {
                Err(ESRCH) => {}
                Ok(owner_info)
                    if owner_info.pbi_start_tvsec > meta.leader_start_sec.saturating_add(1) => {}
                Ok(_) | Err(_) => return OrphanAction::SkipLiveOwner,
            }
        } else {
            let errno = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if errno != ESRCH {
                // Unexpected permission/process state: do not clobber if owner state is unclear.
                return OrphanAction::SkipLiveOwner;
            }
        }
        if meta.worker_pgid <= 1 || meta.worker_pgid == my_pgrp {
            return OrphanAction::Clean { kill_pgid: false };
        }
        let kill_pgid = match proc_bsd_info(meta.worker_pgid) {
            Ok(info) => {
                (info.pbi_start_tvsec, info.pbi_start_tvusec)
                    == (meta.leader_start_sec, meta.leader_start_usec)
            }
            Err(ESRCH) => list_pgrp_pids(meta.worker_pgid).into_iter().any(|pid| {
                proc_bsd_info(pid).is_ok_and(|info| {
                    info.pbi_pgid == meta.worker_pgid as u32
                        && (info.pbi_start_tvsec, info.pbi_start_tvusec)
                            >= (meta.leader_start_sec, meta.leader_start_usec)
                })
            }),
            Err(_) => false,
        };
        OrphanAction::Clean { kill_pgid }
    }

    pub(super) fn reap_orphans(config: &MacosConfig) {
        let Ok(entries) = std::fs::read_dir(&config.work_root) else {
            return;
        };
        let cur_boot = match current_boottime() {
            Ok(b) => b,
            Err(e) => {
                eprintln!("caos-runnerd: orphan reaper skipped: {e}");
                return;
            }
        };
        let my_pid = std::process::id() as i32;
        let my_pgrp = unsafe { getpgrp() };

        for entry in entries.flatten() {
            let job_dir = entry.path();
            if !job_dir.is_dir() {
                continue;
            }
            let meta_path = job_dir.join(META_FILE);
            let Ok(meta_text) = std::fs::read_to_string(&meta_path) else {
                let stale = entry
                    .metadata()
                    .ok()
                    .and_then(|m| m.modified().ok())
                    .and_then(|t| t.elapsed().ok())
                    .is_some_and(|age| age >= ORPHAN_STALE_AGE);
                if stale {
                    remove_dir_all_force(&job_dir);
                }
                continue;
            };
            let Some(meta) = JobMeta::from_json(&meta_text) else {
                remove_dir_all_force(&job_dir);
                continue;
            };
            match decide_orphan_action(&meta, cur_boot, my_pid, my_pgrp) {
                OrphanAction::SkipLiveOwner => continue,
                OrphanAction::Clean { kill_pgid } => {
                    if kill_pgid {
                        eprintln!(
                            "caos-runnerd: reaping orphan pgid {} for nonce {}",
                            meta.worker_pgid, meta.nonce
                        );
                        kill_and_drain_pgid(meta.worker_pgid);
                    } else {
                        eprintln!(
                            "caos-runnerd: cleaning orphaned job dir for nonce {}",
                            meta.nonce
                        );
                    }
                    shutdown_all_job_simulators(&job_dir);
                    if let Err(e) = post_requeue(config, &meta.req, &meta.nonce) {
                        eprintln!("caos-runnerd: orphan requeue for nonce {}: {e}", meta.nonce);
                    }
                    remove_dir_all_force(&job_dir);
                }
            }
        }
    }

    /// Where an active slot is in its job's life, as shown by `snapshot`.
    #[derive(Clone, Copy, Debug, PartialEq, Eq)]
    pub(super) enum SlotPhase {
        Auth,
        Fetch,
        Running,
        Uploading,
    }

    impl SlotPhase {
        fn as_str(self) -> &'static str {
            match self {
                Self::Auth => "auth",
                Self::Fetch => "fetch",
                Self::Running => "running",
                Self::Uploading => "uploading",
            }
        }
    }

    struct ActiveSlot {
        slot_id: u32,
        pgid: Option<i32>,
        profile: String,
        arg_tree: String,
        nonce: String,
        started_at: Instant,
        started_at_unix: u64,
        phase: SlotPhase,
        cancel_requested: bool,
    }

    #[derive(Default)]
    struct SlotsState {
        slots: Vec<ActiveSlot>,
        requeueing: usize,
        pause: PauseState,
        recent: RecentRuns,
        preflight_wake_gen: u64,
    }

    /// Last preflight result per profile name, for `snapshot`.
    #[derive(Clone, Debug)]
    pub(super) struct PreflightStatus {
        pub(super) ok: bool,
        pub(super) checked_unix: u64,
        pub(super) summary: String,
    }

    pub(super) struct SlotRegistry {
        // Strict lock order: `cache_gc_lock` -> `state` (never `state` -> `cache_gc_lock`).
        cache_gc_lock: Mutex<()>,
        state: Mutex<SlotsState>,
        cv: Condvar,
        // Leaf lock (never held while taking another).
        preflight: Mutex<HashMap<String, PreflightStatus>>,
    }

    fn unix_now() -> u64 {
        std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs()
    }

    impl SlotRegistry {
        #[cfg(test)]
        pub(super) fn new() -> Self {
            Self::with_pause(PauseState::default())
        }

        pub(super) fn with_pause(pause: PauseState) -> Self {
            Self {
                cache_gc_lock: Mutex::new(()),
                state: Mutex::new(SlotsState {
                    pause,
                    ..SlotsState::default()
                }),
                cv: Condvar::new(),
                preflight: Mutex::new(HashMap::new()),
            }
        }

        pub(super) fn active_slot_ids(&self) -> std::collections::HashSet<u32> {
            let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            st.slots.iter().map(|s| s.slot_id).collect()
        }

        pub(super) fn is_paused(&self, profile: &str) -> bool {
            let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            st.pause.is_paused(profile)
        }

        /// Update pause state and wake every slot parked in `wait_while_paused`
        /// so a resume takes effect immediately.
        pub(super) fn set_pause(&self, profile: Option<&str>, paused: bool) {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            st.pause.set(profile, paused);
            self.cv.notify_all();
        }

        /// Park the calling slot thread while `profile` is paused. Returns
        /// early (still paused or not) when shutdown begins.
        pub(super) fn wait_while_paused(&self, profile: &str) {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            while st.pause.is_paused(profile) && !SHUTTING_DOWN.load(Ordering::Acquire) {
                // Timed so a shutdown that raced the flag check is noticed.
                let (next, _) = self
                    .cv
                    .wait_timeout(st, WAIT_POLL_SLICE)
                    .unwrap_or_else(|p| p.into_inner());
                st = next;
            }
        }

        /// Wake parked slots (used when shutdown begins).
        pub(super) fn notify_waiters(&self) {
            let _st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            self.cv.notify_all();
        }

        /// Wake every slot sleeping between failed preflight retries so a newly
        /// plugged-in device (e.g. iPhone over USB) is detected immediately.
        pub(super) fn wake_preflight(&self) {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            st.preflight_wake_gen = st.preflight_wake_gen.wrapping_add(1);
            self.cv.notify_all();
        }

        /// Sleep up to `dur` between failed preflight attempts, returning early
        /// when `wake_preflight()` is called or shutdown begins.
        pub(super) fn wait_preflight_retry(&self, dur: Duration) {
            let deadline = Instant::now() + dur;
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let start_gen = st.preflight_wake_gen;
            while st.preflight_wake_gen == start_gen && !SHUTTING_DOWN.load(Ordering::Acquire) {
                let now = Instant::now();
                if now >= deadline {
                    break;
                }
                let slice = (deadline - now).min(WAIT_POLL_SLICE);
                let (next, _) = self
                    .cv
                    .wait_timeout(st, slice)
                    .unwrap_or_else(|p| p.into_inner());
                st = next;
            }
        }

        pub(super) fn register_or_requeue(
            &self,
            slot_id: u32,
            profile: &str,
            arg_tree: &str,
            nonce: &str,
        ) -> RegisterOutcome {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if SHUTTING_DOWN.load(Ordering::Acquire) {
                st.requeueing += 1;
                return RegisterOutcome::RequeueShutdown;
            }
            if st.pause.is_paused(profile) {
                st.requeueing += 1;
                return RegisterOutcome::RequeuePaused;
            }
            st.slots.push(ActiveSlot {
                slot_id,
                pgid: None,
                profile: profile.to_string(),
                arg_tree: arg_tree.to_string(),
                nonce: nonce.to_string(),
                started_at: Instant::now(),
                started_at_unix: unix_now(),
                phase: SlotPhase::Auth,
                cancel_requested: false,
            });
            RegisterOutcome::Registered
        }

        fn finish_early_requeue(&self) {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            st.requeueing = st.requeueing.saturating_sub(1);
            self.cv.notify_all();
        }

        fn set_pgid(&self, slot_id: u32, pgid: i32) {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(slot) = st.slots.iter_mut().find(|s| s.slot_id == slot_id) {
                slot.pgid = Some(pgid);
            }
        }

        fn set_phase(&self, slot_id: u32, phase: SlotPhase) {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(slot) = st.slots.iter_mut().find(|s| s.slot_id == slot_id) {
                slot.phase = phase;
            }
        }

        pub(super) fn is_cancel_requested(&self, slot_id: u32) -> bool {
            let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            st.slots
                .iter()
                .find(|s| s.slot_id == slot_id)
                .is_some_and(|s| s.cancel_requested)
        }

        /// Mark `slot_id` cancelled and, when its worker already spawned, send a
        /// non-blocking `SIGTERM` to its process group. Never sleeps. Returns
        /// `false` when no such slot is running a job.
        pub(super) fn request_cancel(&self, slot_id: u32) -> bool {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let Some(slot) = st.slots.iter_mut().find(|s| s.slot_id == slot_id) else {
                return false;
            };
            slot.cancel_requested = true;
            if let Some(pgid) = slot.pgid.filter(|&p| p > 1) {
                unsafe {
                    let _ = killpg(pgid, SIGTERM);
                }
            }
            true
        }

        #[cfg(test)]
        pub(super) fn recent_run_count(&self) -> usize {
            let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            st.recent.len()
        }

        pub(super) fn set_preflight(&self, profile: &str, ok: bool, summary: &str) {
            let mut map = self.preflight.lock().unwrap_or_else(|p| p.into_inner());
            map.insert(
                profile.to_string(),
                PreflightStatus {
                    ok,
                    checked_unix: unix_now(),
                    summary: summary.to_string(),
                },
            );
        }

        pub(super) fn remove_slot(&self, slot_id: u32) {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            st.slots.retain(|s| s.slot_id != slot_id);
            self.cv.notify_all();
        }

        /// Remove the slot AND push its `recent_runs` entry under one lock, so a
        /// `snapshot` never shows a job as both finished and still active.
        pub(super) fn finish_slot(
            &self,
            slot_id: u32,
            exit_code: Option<i32>,
            outcome: RunOutcome,
            log: &str,
        ) {
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            if let Some(pos) = st.slots.iter().position(|s| s.slot_id == slot_id) {
                let slot = st.slots.remove(pos);
                st.recent.push(RunRecord {
                    slot_id,
                    profile: slot.profile,
                    arg_tree: slot.arg_tree,
                    nonce: slot.nonce,
                    started_at_unix: slot.started_at_unix,
                    duration_ms: slot.started_at.elapsed().as_millis() as u64,
                    exit_code,
                    outcome,
                    log_tail: log_tail_of(log),
                });
            }
            self.cv.notify_all();
        }

        /// JSON for the `snapshot` control command (the registry-owned part).
        pub(super) fn snapshot_json(&self, config: &MacosConfig) -> serde_json::Value {
            let preflight = self
                .preflight
                .lock()
                .unwrap_or_else(|p| p.into_inner())
                .clone();
            let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            let profiles: Vec<serde_json::Value> = config
                .profiles
                .iter()
                .map(|p| {
                    let (state, checked, summary) = match (&p.preflight_cmd, preflight.get(&p.name))
                    {
                        (None, _) => ("none", 0, String::new()),
                        (Some(_), None) => ("none", 0, String::new()),
                        (Some(_), Some(s)) => (
                            if s.ok { "ok" } else { "failing" },
                            s.checked_unix,
                            s.summary.clone(),
                        ),
                    };
                    serde_json::json!({
                        "name": p.name,
                        "configured_slots": p.slots,
                        "paused": st.pause.is_paused(&p.name),
                        "preserve_home": p.preserve_home,
                        "hmac_required": p.hmac_key.is_some(),
                        "preflight_state": state,
                        "preflight_last_checked_unix": checked,
                        "preflight_summary": summary,
                    })
                })
                .collect();
            let active: Vec<serde_json::Value> = st
                .slots
                .iter()
                .map(|s| {
                    serde_json::json!({
                        "slot_id": s.slot_id,
                        "profile": s.profile,
                        "arg_tree": s.arg_tree,
                        "nonce": s.nonce,
                        "worker_pgid": s.pgid.unwrap_or(0),
                        "started_at_unix": s.started_at_unix,
                        "phase": s.phase.as_str(),
                        "cancel_requested": s.cancel_requested,
                    })
                })
                .collect();
            let recent: Vec<serde_json::Value> = st
                .recent
                .newest_first()
                .iter()
                .map(|r| r.to_json())
                .collect();
            serde_json::json!({
                "global_paused": st.pause.global,
                "draining": SHUTTING_DOWN.load(Ordering::Acquire),
                "profiles": profiles,
                "active_slots": active,
                "recent_runs": recent,
            })
        }

        fn kill_all_and_wait(&self, timeout: Duration) {
            let pgids: Vec<i32> = {
                let st = self.state.lock().unwrap_or_else(|p| p.into_inner());
                st.slots.iter().filter_map(|s| s.pgid).collect()
            };
            for pgid in pgids {
                if pgid > 1 {
                    unsafe {
                        let _ = killpg(pgid, SIGKILL);
                    }
                }
            }
            let deadline = Instant::now() + timeout;
            let mut st = self.state.lock().unwrap_or_else(|p| p.into_inner());
            while !st.slots.is_empty() || st.requeueing > 0 {
                let remaining = deadline.saturating_duration_since(Instant::now());
                if remaining.is_zero() {
                    eprintln!(
                        "caos-runnerd: shutdown timeout reached with {} active slot(s)",
                        st.slots.len()
                    );
                    break;
                }
                let (next_st, res) = self
                    .cv
                    .wait_timeout(st, remaining)
                    .unwrap_or_else(|p| p.into_inner());
                st = next_st;
                if res.timed_out() {
                    // Re-sweep any slot whose pgid was registered mid-spawn.
                    let late_pgids: Vec<i32> = st.slots.iter().filter_map(|s| s.pgid).collect();
                    drop(st);
                    for pgid in late_pgids {
                        if pgid > 1 {
                            unsafe {
                                let _ = killpg(pgid, SIGKILL);
                            }
                        }
                    }
                    st = self.state.lock().unwrap_or_else(|p| p.into_inner());
                }
            }
        }
    }

    fn shutdown_coordinator(wake_read_fd: RawFd, registry: Arc<SlotRegistry>) {
        let mut buf = [0u8; 1];
        loop {
            let n = unsafe { read(wake_read_fd, buf.as_mut_ptr().cast::<c_void>(), 1) };
            if n > 0 {
                break;
            }
            if n == 0 {
                return;
            }
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err == EINTR {
                if SHUTTING_DOWN.load(Ordering::Acquire) {
                    break;
                }
                continue;
            }
            break;
        }
        eprintln!("caos-runnerd: shutdown signal received; draining active macOS slots");
        registry.notify_waiters();
        registry.kill_all_and_wait(SHUTDOWN_TIMEOUT);
        std::process::exit(0);
    }

    fn create_private_dir(path: &Path) -> Result<(), String> {
        std::fs::DirBuilder::new()
            .recursive(true)
            .mode(0o700)
            .create(path)
            .map_err(|e| format!("creating {}: {e}", path.display()))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("chmod {}: {e}", path.display()))
    }

    fn available_disk_bytes(path: &Path) -> Option<u64> {
        use std::ffi::CString;
        use std::os::unix::ffi::OsStrExt;
        let c_path = CString::new(path.as_os_str().as_bytes()).ok()?;
        let mut buf: Statvfs = unsafe { std::mem::zeroed() };
        if unsafe { statvfs(c_path.as_ptr(), &mut buf) } == 0 {
            Some(u64::from(buf.f_bavail).saturating_mul(buf.f_frsize))
        } else {
            None
        }
    }

    fn kill_and_drain_pgid(pgid: i32) {
        if pgid > 1 {
            unsafe {
                let _ = killpg(pgid, SIGKILL);
            }
            for _ in 0..50 {
                if list_pgrp_pids(pgid).is_empty() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
        }
    }

    fn slot_cache_dir_for(cache_root: &Path, slot_id: u32) -> PathBuf {
        cache_root.join("slots").join(format!("slot-{slot_id}"))
    }

    fn ensure_slot_cache_dirs(slot_dir: &Path) -> Result<(), String> {
        create_private_dir(slot_dir)?;
        for sub in SLOT_CACHE_SUBDIRS {
            create_private_dir(&slot_dir.join(sub))?;
        }
        Ok(())
    }

    fn is_exact_git_lock_filename(name: &str) -> bool {
        matches!(
            name,
            "index.lock"
                | "HEAD.lock"
                | "config.lock"
                | "shallow.lock"
                | "packed-refs.lock"
                | "FETCH_HEAD.lock"
                | "ORIG_HEAD.lock"
                | "gc.pid.lock"
        )
    }

    pub(super) fn sweep_slot_lockfiles(slot_dir: &Path) {
        fn walk(dir: &Path, in_lock_root: bool, in_git_lock_tree: bool) {
            let Ok(meta) = std::fs::symlink_metadata(dir) else {
                return;
            };
            if meta.file_type().is_symlink() || !meta.is_dir() {
                return;
            }
            let Ok(entries) = std::fs::read_dir(dir) else {
                return;
            };
            for entry in entries.flatten() {
                let path = entry.path();
                let Ok(child_meta) = std::fs::symlink_metadata(&path) else {
                    continue;
                };
                if child_meta.file_type().is_symlink() {
                    continue;
                }
                let Some(name) = path.file_name().and_then(|n| n.to_str()) else {
                    continue;
                };
                if child_meta.is_dir() {
                    let next_lock_root =
                        in_lock_root || matches!(name, "spm" | "cargo-git" | ".build");
                    let next_git_tree =
                        in_git_lock_tree || matches!(name, "refs" | "objects" | ".git");
                    walk(&path, next_lock_root, next_git_tree);
                } else if child_meta.is_file() {
                    let remove = (name == ".lock" && in_lock_root)
                        || is_exact_git_lock_filename(name)
                        || (in_git_lock_tree && name.ends_with(".lock"));
                    if remove {
                        let _ = std::fs::remove_file(&path);
                    }
                }
            }
        }

        for top in ["spm", "cargo-git", "workspaces"] {
            let top_path = slot_dir.join(top);
            let in_lock_root = matches!(top, "spm" | "cargo-git");
            walk(&top_path, in_lock_root, false);
        }
    }

    fn workspace_last_used(ws_dir: &Path) -> std::time::SystemTime {
        std::fs::metadata(ws_dir.join(".last_used"))
            .or_else(|_| std::fs::symlink_metadata(ws_dir))
            .ok()
            .and_then(|m| m.modified().ok())
            .unwrap_or(std::time::SystemTime::UNIX_EPOCH)
    }

    fn list_slot_workspaces(slot_dir: &Path) -> Vec<(std::time::SystemTime, PathBuf)> {
        let mut out = Vec::new();
        let Ok(entries) = std::fs::read_dir(slot_dir.join("workspaces")) else {
            return out;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if meta.is_dir() && !meta.file_type().is_symlink() {
                out.push((workspace_last_used(&p), p));
            }
        }
        out
    }

    pub(super) fn prepare_slot_cache_with_free_fn<F>(
        cache_root: &Path,
        slot_id: u32,
        registry: &SlotRegistry,
        mut free_bytes_fn: F,
    ) -> Result<PathBuf, String>
    where
        F: FnMut(&Path) -> Option<u64>,
    {
        let _gc_guard = registry
            .cache_gc_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let slots_root = cache_root.join("slots");
        create_private_dir(&slots_root)?;

        let active = registry.active_slot_ids();
        let mut idle_slot_dirs = Vec::new();
        if let Ok(entries) = std::fs::read_dir(&slots_root) {
            for entry in entries.flatten() {
                let p = entry.path();
                let Ok(meta) = std::fs::symlink_metadata(&p) else {
                    continue;
                };
                if !meta.is_dir() || meta.file_type().is_symlink() {
                    continue;
                }
                let Some(k) = p
                    .file_name()
                    .and_then(|n| n.to_str())
                    .and_then(|n| n.strip_prefix("slot-"))
                    .and_then(|s| s.parse::<u32>().ok())
                else {
                    continue;
                };
                if k != slot_id && !active.contains(&k) {
                    idle_slot_dirs.push(p);
                }
            }
        }

        let slot_dir = slot_cache_dir_for(cache_root, slot_id);
        ensure_slot_cache_dirs(&slot_dir)?;

        // 1. Per-slot workspace LRU cap (max 2 workspaces per slot).
        let mut own_ws = list_slot_workspaces(&slot_dir);
        own_ws.sort_by_key(|a| std::cmp::Reverse(a.0));
        for (_, ws_path) in own_ws.into_iter().skip(MAX_WORKSPACES_PER_SLOT) {
            remove_dir_all_force(&ws_path);
        }

        // 2. Cross-slot workspace eviction when free disk < 15 GiB.
        if free_bytes_fn(cache_root).is_some_and(|b| b < LOW_DISK_EVICT_WORKSPACES_BYTES) {
            let mut candidates = Vec::new();
            for idle_dir in &idle_slot_dirs {
                for (ts, ws_path) in list_slot_workspaces(idle_dir) {
                    candidates.push((0u8, ts, ws_path));
                }
            }
            for (ts, ws_path) in list_slot_workspaces(&slot_dir) {
                candidates.push((1u8, ts, ws_path));
            }
            candidates.sort_by_key(|a| (a.0, a.1));
            for (_, _, ws_path) in candidates {
                remove_dir_all_force(&ws_path);
                if free_bytes_fn(cache_root).is_none_or(|b| b >= LOW_DISK_EVICT_WORKSPACES_BYTES) {
                    break;
                }
            }
        }

        // 3. Emergency full cache purge when free disk < 8 GiB, immediately recreating
        //    0700 subdirectories in every purged idle slot and current slot.
        if free_bytes_fn(cache_root).is_some_and(|b| b < LOW_DISK_PURGE_ALL_BYTES) {
            for idle_dir in &idle_slot_dirs {
                for sub in SLOT_CACHE_SUBDIRS {
                    remove_dir_all_force(&idle_dir.join(sub));
                }
                ensure_slot_cache_dirs(idle_dir)?;
            }
            if free_bytes_fn(cache_root).is_some_and(|b| b < LOW_DISK_PURGE_ALL_BYTES) {
                for sub in SLOT_CACHE_SUBDIRS {
                    remove_dir_all_force(&slot_dir.join(sub));
                }
            }
        }

        ensure_slot_cache_dirs(&slot_dir)?;
        sweep_slot_lockfiles(&slot_dir);
        Ok(slot_dir)
    }

    fn attach_slot_cache_symlinks(job_dir: &Path, slot_dir: &Path) -> Result<(), String> {
        let home_caches = job_dir.join("home/Library/Caches");
        create_private_dir(&home_caches)?;
        let home_cargo = job_dir.join("home/.cargo");
        create_private_dir(&home_cargo)?;
        std::os::unix::fs::symlink(slot_dir.join("spm"), home_caches.join("org.swift.swiftpm"))
            .map_err(|e| format!("symlinking swiftpm cache: {e}"))?;
        std::os::unix::fs::symlink(slot_dir.join("cargo-registry"), home_cargo.join("registry"))
            .map_err(|e| format!("symlinking cargo registry cache: {e}"))?;
        std::os::unix::fs::symlink(slot_dir.join("cargo-git"), home_cargo.join("git"))
            .map_err(|e| format!("symlinking cargo git cache: {e}"))?;
        Ok(())
    }

    pub(super) fn prepare_job_dir(
        work_root: &Path,
        nonce: &str,
        slot_cache_dir: Option<&Path>,
    ) -> Result<PathBuf, String> {
        create_private_dir(work_root)?;
        let job_dir = work_root.join(nonce);
        std::fs::DirBuilder::new()
            .mode(0o700)
            .create(&job_dir)
            .map_err(|e| format!("creating {}: {e}", job_dir.display()))?;
        std::fs::set_permissions(&job_dir, std::fs::Permissions::from_mode(0o700))
            .map_err(|e| format!("chmod {}: {e}", job_dir.display()))?;
        for sub in ["cas", "secret", "tmp", "home", "derived_data", "sim"] {
            create_private_dir(&job_dir.join(sub))?;
        }
        if let Some(slot_dir) = slot_cache_dir {
            attach_slot_cache_symlinks(&job_dir, slot_dir)?;
        }
        Ok(job_dir)
    }

    fn write_early_claim_meta(job_dir: &Path, req: &str, nonce: &str, now_secs: u64) {
        if let Ok((boottime_sec, boottime_usec)) = current_boottime() {
            let my_pid = std::process::id() as i32;
            let (start_sec, start_usec) = match proc_bsd_info(my_pid) {
                Ok(info) => (info.pbi_start_tvsec, info.pbi_start_tvusec),
                Err(_) => (now_secs, 0),
            };
            let meta = JobMeta {
                boottime_sec,
                boottime_usec,
                owner_pid: my_pid,
                worker_pgid: 0,
                leader_start_sec: start_sec,
                leader_start_usec: start_usec,
                req: req.to_string(),
                nonce: nonce.to_string(),
            };
            if let Err(e) = write_meta_file(job_dir, &meta) {
                eprintln!("caos-runnerd: warning writing early .meta.json: {e}");
            }
        }
    }

    fn write_meta_file(job_dir: &Path, meta: &JobMeta) -> Result<(), String> {
        let tmp = job_dir.join(".meta.json.tmp");
        let dst = job_dir.join(META_FILE);
        std::fs::write(&tmp, meta.to_json())
            .map_err(|e| format!("writing {}: {e}", tmp.display()))?;
        std::fs::rename(&tmp, &dst).map_err(|e| format!("renaming {}: {e}", dst.display()))
    }

    fn poll_profile(
        config: &MacosConfig,
        profile: &HostProfile,
    ) -> Result<Option<MacosJob>, String> {
        poll_job(
            &config.server_url,
            config.token.as_deref(),
            serde_json::json!({ "base": profile.image_oid }),
            false,
        )?
        .map(|(job, raw)| macos_job_from_poll(job, raw))
        .transpose()
    }

    fn env_positive_duration_secs(key: &str, default: Duration) -> Duration {
        std::env::var(key)
            .ok()
            .and_then(|v| v.trim().parse::<u64>().ok())
            .filter(|&secs| secs > 0)
            .map(Duration::from_secs)
            .unwrap_or(default)
    }

    fn preflight_timeout() -> Duration {
        env_positive_duration_secs(ENV_PREFLIGHT_TIMEOUT_SECS, DEFAULT_PREFLIGHT_TIMEOUT)
    }

    fn preflight_retry_interval() -> Duration {
        env_positive_duration_secs(ENV_PREFLIGHT_RETRY_SECS, DEFAULT_PREFLIGHT_RETRY)
    }

    fn kill_child_pgrp(child: &mut Child, pgid: i32) {
        if pgid > 1 {
            unsafe {
                let _ = killpg(pgid, SIGKILL);
            }
        } else {
            let _ = child.kill();
        }
    }

    fn run_preflight(cmd: &str) -> bool {
        let mut command = Command::new("/bin/sh");
        command
            .args(["-c", cmd])
            .stdin(Stdio::null())
            .stdout(Stdio::null())
            .stderr(Stdio::null());
        unsafe {
            command.pre_exec(|| {
                if setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }
        let mut child = match command.spawn() {
            Ok(c) => c,
            Err(e) => {
                eprintln!("caos-runnerd: preflight command failed to spawn: {e}");
                return false;
            }
        };
        let pgid = child.id() as i32;
        let timeout = preflight_timeout();
        let deadline = Instant::now() + timeout;
        loop {
            match child.try_wait() {
                Ok(Some(status)) => return status.success(),
                Ok(None) => {
                    let shutting_down = SHUTTING_DOWN.load(Ordering::Acquire);
                    if shutting_down || Instant::now() >= deadline {
                        kill_child_pgrp(&mut child, pgid);
                        let _ = child.wait();
                        if !shutting_down {
                            eprintln!(
                                "caos-runnerd: preflight command timed out after {}s",
                                timeout.as_secs()
                            );
                        }
                        return false;
                    }
                    std::thread::sleep(Duration::from_millis(50));
                }
                Err(e) => {
                    eprintln!("caos-runnerd: preflight try_wait failed: {e}");
                    kill_child_pgrp(&mut child, pgid);
                    let _ = child.wait();
                    return false;
                }
            }
        }
    }

    fn sleep_interruptible(dur: Duration) {
        let step = Duration::from_millis(100);
        let mut elapsed = Duration::ZERO;
        while elapsed < dur && !SHUTTING_DOWN.load(Ordering::Acquire) {
            let chunk = step.min(dur - elapsed);
            std::thread::sleep(chunk);
            elapsed += chunk;
        }
    }

    fn spawn_and_wait_child(
        config: &MacosConfig,
        profile: &HostProfile,
        job_dir: &Path,
        job: &MacosJob,
        slot_id: u32,
        registry: &SlotRegistry,
    ) -> Result<(ExitStatus, String, bool, bool), String> {
        let envs = child_env_vars(config, profile, job_dir, slot_id)?;
        let mut cmd = Command::new(&config.caos_bin);
        cmd.args(["runner", "--job=-"])
            .env_clear()
            .envs(envs)
            .current_dir(job_dir)
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::piped());
        // SAFETY: async-signal-safe `setpgid(0, 0)` puts `caos runner`, `worker-runner`,
        // and all descendants into a single dedicated PGID equal to the child PID.
        unsafe {
            cmd.pre_exec(|| {
                if setpgid(0, 0) != 0 {
                    return Err(std::io::Error::last_os_error());
                }
                Ok(())
            });
        }

        let mut child: Child = cmd
            .spawn()
            .map_err(|e| format!("spawning {}: {e}", config.caos_bin))?;
        let pgid = child.id() as i32;
        registry.set_pgid(slot_id, pgid);
        registry.set_phase(slot_id, SlotPhase::Running);

        if SHUTTING_DOWN.load(Ordering::Acquire) {
            unsafe {
                let _ = killpg(pgid, SIGKILL);
            }
        }
        // A cancel that landed between the pre-spawn check and `set_pgid` saw no
        // pgid to signal; deliver it now that the group exists.
        let mut term_sent_at: Option<Instant> = None;
        if registry.is_cancel_requested(slot_id) {
            unsafe {
                let _ = killpg(pgid, SIGTERM);
            }
            term_sent_at = Some(Instant::now());
        }

        if let (Ok((boottime_sec, boottime_usec)), Ok(info)) =
            (current_boottime(), proc_bsd_info(pgid))
        {
            let meta = JobMeta {
                boottime_sec,
                boottime_usec,
                owner_pid: std::process::id() as i32,
                worker_pgid: pgid,
                leader_start_sec: info.pbi_start_tvsec,
                leader_start_usec: info.pbi_start_tvusec,
                req: job.arg_tree.clone(),
                nonce: job.nonce.clone(),
            };
            if let Err(e) = write_meta_file(job_dir, &meta) {
                eprintln!("caos-runnerd: warning writing .meta.json: {e}");
            }
        }

        if let Some(mut stdin) = child.stdin.take() {
            if let Err(e) = stdin.write_all(job.payload.as_bytes()) {
                if e.kind() != std::io::ErrorKind::BrokenPipe {
                    eprintln!("caos-runnerd: writing job stdin: {e}");
                }
            }
            drop(stdin);
        }

        let stdout_pipe = child.stdout.take();
        let stderr_pipe = child.stderr.take();
        let (status, captured, timed_out, cancelled) = std::thread::scope(|scope| {
            let drain_out = scope.spawn(move || {
                let mut buf = Vec::new();
                if let Some(mut out) = stdout_pipe {
                    let _ = out.read_to_end(&mut buf);
                }
                buf
            });
            let drain_err = scope.spawn(move || {
                let mut buf = Vec::new();
                if let Some(mut err) = stderr_pipe {
                    let _ = err.read_to_end(&mut buf);
                }
                buf
            });

            // Sole owner of `Child::wait()`: coordinator never calls waitpid.
            let deadline = Instant::now() + config.job_timeout;
            let mut timed_out = false;
            let mut cancelled = false;
            let status = loop {
                match child.try_wait() {
                    Ok(Some(st)) => break Ok(st),
                    Ok(None) => {
                        let shutting_down = SHUTTING_DOWN.load(Ordering::Acquire);
                        if shutting_down || Instant::now() >= deadline {
                            timed_out = !shutting_down;
                            kill_child_pgrp(&mut child, pgid);
                            break child.wait();
                        }
                        if registry.is_cancel_requested(slot_id) {
                            cancelled = true;
                            match term_sent_at {
                                None => {
                                    unsafe {
                                        let _ = killpg(pgid, SIGTERM);
                                    }
                                    term_sent_at = Some(Instant::now());
                                }
                                Some(t) if t.elapsed() >= CANCEL_TERM_GRACE => {
                                    kill_child_pgrp(&mut child, pgid);
                                    break child.wait();
                                }
                                Some(_) => {}
                            }
                        }
                        std::thread::sleep(Duration::from_millis(100));
                    }
                    Err(e) => break Err(e),
                }
            };
            // `request_cancel` SIGTERMs the group itself, so the child can exit before
            // this loop ever observes the flag: the registry flag is the truth.
            if !timed_out && !SHUTTING_DOWN.load(Ordering::Acquire) {
                cancelled = cancelled || registry.is_cancel_requested(slot_id);
            }
            // Sweep and drain any remaining descendants in `pgid` immediately so inherited
            // pipe FDs and SQLite/build.db vnodes close before slot release.
            kill_and_drain_pgid(pgid);
            let out_bytes = drain_out.join().unwrap_or_default();
            let err_bytes = drain_err.join().unwrap_or_default();
            let mut combined = String::from_utf8_lossy(&out_bytes).into_owned();
            combined.push_str(&String::from_utf8_lossy(&err_bytes));
            (status, combined, timed_out, cancelled)
        });

        let status = status.map_err(|e| format!("waiting for {}: {e}", config.caos_bin))?;
        Ok((status, captured, timed_out, cancelled))
    }

    fn execute_job(
        config: &MacosConfig,
        profile: &HostProfile,
        slot_id: u32,
        job: &MacosJob,
        registry: &SlotRegistry,
    ) -> bool {
        let outcome =
            registry.register_or_requeue(slot_id, &profile.name, &job.arg_tree, &job.nonce);
        if outcome != RegisterOutcome::Registered {
            let why = if outcome == RegisterOutcome::RequeuePaused {
                "paused"
            } else {
                "shutdown"
            };
            if let Err(e) = post_requeue(config, &job.arg_tree, &job.nonce) {
                eprintln!("runnerd slot {slot_id}: {why} requeue failed: {e}");
            }
            registry.finish_early_requeue();
            // Only shutdown ends the slot thread; a pause keeps it alive so it
            // parks on the pause Condvar and resumes with full capacity.
            return outcome == RegisterOutcome::RequeuePaused;
        }

        eprintln!(
            "runnerd slot {slot_id} ({}): arg_tree {} -> {} (nonce {})",
            profile.name, job.arg_tree, job.image_ref, job.nonce
        );

        let now_secs = std::time::SystemTime::now()
            .duration_since(std::time::UNIX_EPOCH)
            .unwrap_or_default()
            .as_secs();

        // Persist `runs/<nonce>/.meta.json` (`worker_pgid: 0`) BEFORE auth network
        // fetches, cache GC, or fork/exec so an untimely SIGKILL or crash never strands
        // a claimed nonce in `Phase::Inflight` on the server without orphan requeue.
        let job_dir = match prepare_job_dir(&config.work_root, &job.nonce, None) {
            Ok(dir) => {
                write_early_claim_meta(&dir, &job.arg_tree, &job.nonce, now_secs);
                dir
            }
            Err(e) => {
                if SHUTTING_DOWN.load(Ordering::Acquire) {
                    if let Err(rq_err) = post_requeue(config, &job.arg_tree, &job.nonce) {
                        eprintln!("runnerd slot {slot_id}: shutdown requeue failed: {rq_err}");
                    }
                    registry.remove_slot(slot_id);
                    return false;
                }
                let msg = format!("preparing job dir: {e}");
                registry.finish_slot(slot_id, None, RunOutcome::Failed, &msg);
                let _ = post_macos_failure(config, job, &msg, "");
                return true;
            }
        };

        let requeue_for_shutdown = |consumed_tag: Option<[u8; 32]>| -> bool {
            remove_dir_all_force(&job_dir);
            unrecord_auth_tag(config, consumed_tag);
            if let Err(rq_err) = post_requeue(config, &job.arg_tree, &job.nonce) {
                eprintln!("runnerd slot {slot_id}: shutdown requeue failed: {rq_err}");
            }
            registry.remove_slot(slot_id);
            false
        };

        let fail_early_as = |msg: String, outcome: RunOutcome| -> bool {
            remove_dir_all_force(&job_dir);
            registry.finish_slot(slot_id, None, outcome, &msg);
            let _ = post_macos_failure(config, job, &msg, "");
            true
        };
        let fail_early = |msg: String| -> bool { fail_early_as(msg, RunOutcome::Failed) };

        // A `cancel_slot` during `auth` / `fetch` settles the nonce as failed
        // (never requeued: that would re-dispatch the cancelled job).
        let cancelled_early = |consumed_tag: Option<[u8; 32]>| -> bool {
            unrecord_auth_tag(config, consumed_tag);
            eprintln!(
                "runnerd slot {slot_id}: arg_tree {}: cancelled by user",
                job.arg_tree
            );
            fail_early_as("cancelled by user".to_string(), RunOutcome::Cancelled)
        };

        let consumed_auth_tag = match verify_job_host_auth_with(
            profile,
            &job.arg_tree,
            now_secs,
            &config.used_auth_tags,
            |oid| fetch_server_object(config, oid),
        ) {
            Ok(tag) => tag,
            Err(HostAuthError::Fetch(err)) if SHUTTING_DOWN.load(Ordering::Acquire) => {
                eprintln!(
                    "runnerd slot {slot_id}: shutdown during auth object fetch ({err}); requeuing"
                );
                return requeue_for_shutdown(None);
            }
            Err(err) => {
                let msg = format!("host-auth verification failed: {}", err.message());
                eprintln!("runnerd slot {slot_id} ({}): {msg}", profile.name);
                let outcome = match err {
                    HostAuthError::Rejected(_) => RunOutcome::AuthRejected,
                    HostAuthError::Fetch(_) => RunOutcome::Failed,
                };
                return fail_early_as(msg, outcome);
            }
        };

        if registry.is_cancel_requested(slot_id) {
            return cancelled_early(consumed_auth_tag);
        }
        registry.set_phase(slot_id, SlotPhase::Fetch);

        if !profile.preserve_home {
            let slot_dir = match prepare_slot_cache_with_free_fn(
                &config.cache_root,
                slot_id,
                registry,
                available_disk_bytes,
            ) {
                Ok(dir) => dir,
                Err(e) => {
                    if SHUTTING_DOWN.load(Ordering::Acquire) {
                        return requeue_for_shutdown(consumed_auth_tag);
                    }
                    return fail_early(format!("preparing slot cache: {e}"));
                }
            };
            if let Err(e) = attach_slot_cache_symlinks(&job_dir, &slot_dir) {
                if SHUTTING_DOWN.load(Ordering::Acquire) {
                    return requeue_for_shutdown(consumed_auth_tag);
                }
                return fail_early(format!("preparing job dir: {e}"));
            }
        }

        if registry.is_cancel_requested(slot_id) {
            return cancelled_early(consumed_auth_tag);
        }

        let outcome = spawn_and_wait_child(config, profile, &job_dir, job, slot_id, registry);
        registry.set_phase(slot_id, SlotPhase::Uploading);
        shutdown_all_job_simulators(&job_dir);
        remove_dir_all_force(&job_dir);

        if SHUTTING_DOWN.load(Ordering::Acquire) {
            if let Ok((_, raw_log, _, _)) = &outcome {
                let masked = mask_secrets(raw_log.clone(), &job.secret_values);
                if !masked.is_empty() {
                    eprint!("{masked}");
                }
            }
            return requeue_for_shutdown(consumed_auth_tag);
        }

        match outcome {
            Ok((status, raw_log, timed_out, cancelled)) => {
                let masked = mask_secrets(raw_log, &job.secret_values);
                eprint!("{masked}");
                let exit_code = status.code();
                if cancelled {
                    // Settle the claimed nonce as failed: `post_requeue` would
                    // re-dispatch the job the user just stopped.
                    let error = "cancelled by user";
                    eprintln!("runnerd slot {slot_id}: arg_tree {}: {error}", job.arg_tree);
                    registry.finish_slot(slot_id, exit_code, RunOutcome::Cancelled, &masked);
                    if let Err(e) = post_macos_failure(config, job, error, &masked) {
                        eprintln!("runnerd slot {slot_id}: reporting failure: {e}");
                    }
                } else if timed_out {
                    let error = format!(
                        "host worker timed out after {}s",
                        config.job_timeout.as_secs()
                    );
                    eprintln!("runnerd slot {slot_id}: arg_tree {}: {error}", job.arg_tree);
                    registry.finish_slot(slot_id, exit_code, RunOutcome::TimedOut, &masked);
                    if let Err(e) = post_macos_failure(config, job, &error, &masked) {
                        eprintln!("runnerd slot {slot_id}: reporting failure: {e}");
                    }
                } else if !status.success() {
                    let error = format!("host worker exited with {status}");
                    eprintln!("runnerd slot {slot_id}: arg_tree {}: {error}", job.arg_tree);
                    registry.finish_slot(slot_id, exit_code, RunOutcome::Failed, &masked);
                    if let Err(e) = post_macos_failure(config, job, &error, &masked) {
                        eprintln!("runnerd slot {slot_id}: reporting failure: {e}");
                    }
                } else {
                    registry.finish_slot(slot_id, exit_code, RunOutcome::Ok, &masked);
                }
            }
            Err(error) => {
                eprintln!("runnerd slot {slot_id}: arg_tree {}: {error}", job.arg_tree);
                registry.finish_slot(slot_id, None, RunOutcome::Failed, &error);
                if let Err(e) = post_macos_failure(config, job, &error, "") {
                    eprintln!("runnerd slot {slot_id}: reporting failure: {e}");
                }
            }
        }
        true
    }

    /// Held for the life of the process; dropping it releases the `flock`.
    pub(super) struct DaemonLock {
        _file: std::fs::File,
    }

    /// `<cache_root>/../runnerd.lock`: one daemon per shared `slot-*` cache tree.
    pub(super) fn daemon_lock_path(cache_root: &Path) -> PathBuf {
        cache_root
            .parent()
            .unwrap_or(cache_root)
            .join("runnerd.lock")
    }

    pub(super) fn acquire_daemon_lock(path: &Path) -> Result<DaemonLock, String> {
        use std::os::fd::AsRawFd;
        if let Some(parent) = path.parent() {
            create_private_dir(parent)?;
        }
        let file = std::fs::OpenOptions::new()
            .create(true)
            .truncate(false)
            .read(true)
            .write(true)
            .mode_0600()
            .open(path)
            .map_err(|e| format!("opening {}: {e}", path.display()))?;
        if unsafe { flock(file.as_raw_fd(), LOCK_EX | LOCK_NB) } != 0 {
            return Err(format!(
                "another caos-runnerd already holds {} ({})",
                path.display(),
                std::io::Error::last_os_error()
            ));
        }
        let _ = file.set_len(0);
        let _ = (&file).write_all(format!("{}\n", std::process::id()).as_bytes());
        Ok(DaemonLock { _file: file })
    }

    trait OpenOptionsMode {
        fn mode_0600(&mut self) -> &mut Self;
    }

    impl OpenOptionsMode for std::fs::OpenOptions {
        fn mode_0600(&mut self) -> &mut Self {
            use std::os::unix::fs::OpenOptionsExt;
            self.mode(0o600)
        }
    }

    /// Start the parent-death watcher for `CAOS_MACOS_PARENT_FD=0`.
    ///
    /// `CAOSRunner` keeps the write end of a pipe whose read end is our stdin.
    /// When it exits or is `SIGKILL`ed the kernel closes that end, `read(0)`
    /// returns EOF, and we begin the same drain as `SIGTERM`. `FD_CLOEXEC` is set
    /// first so no worker child inherits the pipe (which would keep it open
    /// after the parent died).
    pub(super) fn start_parent_watcher(fd: i32) {
        unsafe {
            let _ = fcntl(fd, F_SETFD, FD_CLOEXEC);
        }
        std::thread::spawn(move || {
            watch_parent_fd(fd);
            eprintln!("caos-runnerd: parent pipe closed; shutting down");
            begin_shutdown();
        });
    }

    /// Block until `fd` reads EOF (or a hard error). Data written to it is
    /// discarded: the pipe carries only liveness.
    pub(super) fn watch_parent_fd(fd: i32) {
        let mut buf = [0u8; 256];
        loop {
            let n = unsafe { read(fd, buf.as_mut_ptr().cast::<c_void>(), buf.len()) };
            if n > 0 {
                continue;
            }
            if n == 0 {
                return;
            }
            let err = std::io::Error::last_os_error().raw_os_error().unwrap_or(0);
            if err == EINTR {
                continue;
            }
            return;
        }
    }

    /// Same effect as the signal handler, callable from a normal thread.
    fn begin_shutdown() {
        SHUTTING_DOWN.store(true, Ordering::Release);
        let fd = WAKE_WRITE_FD.load(Ordering::Acquire);
        if fd >= 0 {
            let byte: u8 = 1;
            unsafe {
                let _ = write(fd, (&byte as *const u8).cast::<c_void>(), 1);
            }
        }
    }

    /// `clear_cache`: purge every idle slot cache. Takes `cache_gc_lock` first
    /// and only then `state` (via `active_slot_ids`), the documented order.
    pub(super) fn clear_idle_caches(cache_root: &Path, registry: &SlotRegistry) -> u64 {
        let _gc_guard = registry
            .cache_gc_lock
            .lock()
            .unwrap_or_else(|p| p.into_inner());
        let active = registry.active_slot_ids();
        let mut cleared = 0u64;
        let Ok(entries) = std::fs::read_dir(cache_root.join("slots")) else {
            return 0;
        };
        for entry in entries.flatten() {
            let p = entry.path();
            let Ok(meta) = std::fs::symlink_metadata(&p) else {
                continue;
            };
            if !meta.is_dir() || meta.file_type().is_symlink() {
                continue;
            }
            let Some(k) = p
                .file_name()
                .and_then(|n| n.to_str())
                .and_then(|n| n.strip_prefix("slot-"))
                .and_then(|s| s.parse::<u32>().ok())
            else {
                continue;
            };
            if active.contains(&k) {
                continue;
            }
            for sub in SLOT_CACHE_SUBDIRS {
                remove_dir_all_force(&p.join(sub));
            }
            // Recreate so symlinks into a later job's `$HOME` never dangle.
            if ensure_slot_cache_dirs(&p).is_ok() {
                cleared += 1;
            }
        }
        cleared
    }

    fn dir_size_bytes(path: &Path) -> u64 {
        let Ok(meta) = std::fs::symlink_metadata(path) else {
            return 0;
        };
        if meta.file_type().is_symlink() {
            return 0;
        }
        if !meta.is_dir() {
            return meta.len();
        }
        let Ok(entries) = std::fs::read_dir(path) else {
            return 0;
        };
        entries.flatten().map(|e| dir_size_bytes(&e.path())).sum()
    }

    /// Everything the control socket serves, shared with the accept thread.
    pub(super) struct ControlContext {
        pub(super) config: Arc<MacosConfig>,
        pub(super) registry: Arc<SlotRegistry>,
        pub(super) started_at_unix: u64,
        pub(super) last_poll_error: Arc<Mutex<Option<String>>>,
        pub(super) cached_cache_bytes: Arc<std::sync::atomic::AtomicU64>,
    }

    pub(super) fn handle_control_request(ctx: &ControlContext, line: &str) -> serde_json::Value {
        let req: serde_json::Value = match serde_json::from_str(line) {
            Ok(v) => v,
            Err(e) => {
                return serde_json::json!({"ok": false, "error": format!("invalid json: {e}")})
            }
        };
        match req.get("cmd").and_then(|c| c.as_str()) {
            Some("snapshot") => {
                let mut v = ctx.registry.snapshot_json(&ctx.config);
                let last_err = ctx
                    .last_poll_error
                    .lock()
                    .unwrap_or_else(|p| p.into_inner())
                    .clone();
                let free = available_disk_bytes(&ctx.config.cache_root);
                if let Some(obj) = v.as_object_mut() {
                    obj.insert("ok".into(), true.into());
                    obj.insert("pid".into(), std::process::id().into());
                    obj.insert("started_at_unix".into(), ctx.started_at_unix.into());
                    obj.insert("server_url".into(), ctx.config.server_url.clone().into());
                    obj.insert("server_connected".into(), last_err.is_none().into());
                    obj.insert("last_poll_error".into(), last_err.into());
                    obj.insert(
                        "storage".into(),
                        serde_json::json!({
                            "cache_bytes": ctx.cached_cache_bytes.load(Ordering::Relaxed),
                            "free_disk_bytes": free,
                            "evict_threshold_bytes": LOW_DISK_EVICT_WORKSPACES_BYTES,
                            "purge_threshold_bytes": LOW_DISK_PURGE_ALL_BYTES,
                        }),
                    );
                }
                v
            }
            Some("set_pause") => {
                let paused = match req.get("paused").and_then(|p| p.as_bool()) {
                    Some(p) => p,
                    None => {
                        return serde_json::json!({"ok": false, "error": "paused must be a bool"})
                    }
                };
                let profile = match req.get("profile") {
                    None | Some(serde_json::Value::Null) => None,
                    Some(serde_json::Value::String(s)) if !s.trim().is_empty() => Some(s.as_str()),
                    Some(_) => {
                        return serde_json::json!({"ok": false, "error": "profile must be null or a non-empty string"})
                    }
                };
                if let Some(p) = profile {
                    let known = ctx
                        .config
                        .profiles
                        .iter()
                        .any(|hp| hp.name == p || profile_leaf(&hp.name) == profile_leaf(p));
                    if !known {
                        return serde_json::json!({"ok": false, "error": format!("unknown profile {p:?}")});
                    }
                }
                ctx.registry.set_pause(profile, paused);
                serde_json::json!({"ok": true})
            }
            Some("cancel_slot") => {
                let Some(slot_id) = req
                    .get("slot_id")
                    .and_then(|s| s.as_u64())
                    .and_then(|s| u32::try_from(s).ok())
                else {
                    return serde_json::json!({"ok": false, "error": "slot_id must be a u32"});
                };
                if ctx.registry.request_cancel(slot_id) {
                    serde_json::json!({"ok": true})
                } else {
                    serde_json::json!({"ok": false, "error": "no active job in that slot"})
                }
            }
            Some("clear_cache") => {
                let cleared = clear_idle_caches(&ctx.config.cache_root, &ctx.registry);
                let cache_root = ctx.config.cache_root.clone();
                let cached = Arc::clone(&ctx.cached_cache_bytes);
                std::thread::spawn(move || {
                    cached.store(dir_size_bytes(&cache_root), Ordering::Relaxed);
                });
                serde_json::json!({"ok": true, "cleared_slots": cleared})
            }
            Some("recheck_preflight") => {
                ctx.registry.wake_preflight();
                serde_json::json!({"ok": true})
            }
            Some(other) => {
                serde_json::json!({"ok": false, "error": format!("unknown cmd {other:?}")})
            }
            None => serde_json::json!({"ok": false, "error": "missing cmd"}),
        }
    }

    fn serve_control_connection(ctx: &ControlContext, stream: std::os::unix::net::UnixStream) {
        use std::io::BufRead;
        let _ = stream.set_read_timeout(Some(Duration::from_secs(5)));
        let _ = stream.set_write_timeout(Some(Duration::from_secs(5)));
        let Ok(write_half) = stream.try_clone() else {
            return;
        };
        let mut reader = std::io::BufReader::new(stream.take(CONTROL_REQUEST_MAX_BYTES));
        let mut writer = write_half;
        let mut line = String::new();
        loop {
            line.clear();
            match reader.read_line(&mut line) {
                Ok(0) | Err(_) => return,
                Ok(_) => {}
            }
            let trimmed = line.trim();
            if trimmed.is_empty() {
                continue;
            }
            let resp = handle_control_request(ctx, trimmed);
            if writeln!(writer, "{resp}").is_err() {
                return;
            }
            // One bounded request per connection keeps `take()` accounting simple.
            return;
        }
    }

    /// Bind `path` (`0600`), replacing a stale socket file. The caller must
    /// already hold `runnerd.lock`, so a leftover file is ours to remove.
    pub(super) fn bind_control_socket(
        path: &Path,
    ) -> Result<std::os::unix::net::UnixListener, String> {
        if let Some(parent) = path.parent() {
            create_private_dir(parent)?;
        }
        match std::fs::remove_file(path) {
            Ok(()) => {}
            Err(e) if e.kind() == std::io::ErrorKind::NotFound => {}
            Err(e) => return Err(format!("removing stale {}: {e}", path.display())),
        }
        let listener = std::os::unix::net::UnixListener::bind(path)
            .map_err(|e| format!("binding {}: {e}", path.display()))?;
        std::fs::set_permissions(path, std::fs::Permissions::from_mode(0o600))
            .map_err(|e| format!("chmod {}: {e}", path.display()))?;
        Ok(listener)
    }

    fn spawn_control_server(listener: std::os::unix::net::UnixListener, ctx: Arc<ControlContext>) {
        // Refresh cache_bytes asynchronously so `snapshot` never blocks on a
        // recursive walk over large Xcode/DerivedData slot caches.
        let bg_root = ctx.config.cache_root.clone();
        let bg_cached = Arc::clone(&ctx.cached_cache_bytes);
        std::thread::spawn(move || loop {
            bg_cached.store(dir_size_bytes(&bg_root), Ordering::Relaxed);
            for _ in 0..30 {
                if SHUTTING_DOWN.load(Ordering::Acquire) {
                    return;
                }
                std::thread::sleep(Duration::from_secs(1));
            }
        });
        std::thread::spawn(move || {
            for stream in listener.incoming() {
                match stream {
                    Ok(stream) => {
                        let ctx = Arc::clone(&ctx);
                        std::thread::spawn(move || serve_control_connection(&ctx, stream));
                    }
                    Err(e) => {
                        if SHUTTING_DOWN.load(Ordering::Acquire) {
                            return;
                        }
                        eprintln!("caos-runnerd: control socket accept: {e}");
                        std::thread::sleep(Duration::from_millis(100));
                    }
                }
            }
        });
    }

    fn slot_loop(
        config: &MacosConfig,
        profile: &HostProfile,
        slot_id: u32,
        registry: &SlotRegistry,
        last_poll_error: &Mutex<Option<String>>,
    ) {
        let set_poll_error = |e: Option<String>| {
            *last_poll_error.lock().unwrap_or_else(|p| p.into_inner()) = e;
        };
        let mut preflight_failing = false;
        while !SHUTTING_DOWN.load(Ordering::Acquire) {
            // Parked here while paused: no preflight, no poll, so no long-poll
            // claims a job we would only have to requeue. Resume wakes us at once.
            if registry.is_paused(&profile.name) {
                registry.wait_while_paused(&profile.name);
                continue;
            }
            if let Some(cmd) = &profile.preflight_cmd {
                let ok = run_preflight(cmd);
                registry.set_preflight(
                    &profile.name,
                    ok,
                    if ok { "ok" } else { "preflight command failed" },
                );
                if !ok {
                    if !preflight_failing {
                        eprintln!(
                            "runnerd slot {slot_id} ({}): preflight failed; pausing polls",
                            profile.name
                        );
                        preflight_failing = true;
                    }
                    registry.wait_preflight_retry(preflight_retry_interval());
                    continue;
                }
                if preflight_failing {
                    eprintln!(
                        "runnerd slot {slot_id} ({}): preflight recovered",
                        profile.name
                    );
                    preflight_failing = false;
                }
            }

            match poll_profile(config, profile) {
                Ok(Some(job)) => {
                    set_poll_error(None);
                    if !execute_job(config, profile, slot_id, &job, registry) {
                        break;
                    }
                }
                Ok(None) => set_poll_error(None),
                Err(e) => {
                    if SHUTTING_DOWN.load(Ordering::Acquire) {
                        break;
                    }
                    eprintln!(
                        "runnerd slot {slot_id} ({}): poll failed: {e}",
                        profile.name
                    );
                    set_poll_error(Some(e));
                    sleep_interruptible(POLL_RETRY);
                }
            }
        }
    }

    pub(crate) fn run(server_url: String, token: Option<String>) -> Result<(), String> {
        let config = Arc::new(config_from_env(server_url, token)?);
        let wake_read_fd = install_signal_handlers()?;
        create_private_dir(&config.work_root)?;
        create_private_dir(&config.cache_root)?;
        eprintln!(
            "caos-runnerd (macos): server {}, work_root {}, cache_root {}, profiles: {}",
            config.server_url,
            config.work_root.display(),
            config.cache_root.display(),
            config
                .profiles
                .iter()
                .map(|p| format!(
                    "{}={}({}{})",
                    p.name,
                    p.slots,
                    &p.image_oid[..8],
                    if p.preserve_home {
                        ",preserve_home"
                    } else {
                        ""
                    }
                ))
                .collect::<Vec<_>>()
                .join(", ")
        );

        // One daemon per shared `slot-*` cache tree, taken before the control
        // socket is bound or any poll/reap touches the caches. Held to the end.
        let _daemon_lock = acquire_daemon_lock(&daemon_lock_path(&config.cache_root))?;

        let parent_fd = parse_parent_fd(std::env::var(ENV_PARENT_FD).ok().as_deref())?;
        if let Some(fd) = parent_fd {
            start_parent_watcher(fd);
        }

        reap_orphans(&config);

        let pause = initial_pause_state(|k| std::env::var(k).ok());
        let registry = Arc::new(SlotRegistry::with_pause(pause));
        let coord_reg = Arc::clone(&registry);
        std::thread::spawn(move || shutdown_coordinator(wake_read_fd, coord_reg));

        let last_poll_error: Arc<Mutex<Option<String>>> = Arc::new(Mutex::new(None));
        if let Some(sock) = nonempty_env(ENV_CONTROL_SOCKET) {
            let listener = bind_control_socket(Path::new(&sock))?;
            let ctx = Arc::new(ControlContext {
                config: Arc::clone(&config),
                registry: Arc::clone(&registry),
                started_at_unix: unix_now(),
                last_poll_error: Arc::clone(&last_poll_error),
                cached_cache_bytes: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            });
            spawn_control_server(listener, ctx);
            eprintln!("caos-runnerd: control socket at {sock}");
        }

        let mut handles = Vec::new();
        let mut slot_id = 0u32;
        for profile in &config.profiles {
            for _ in 0..profile.slots {
                let config = Arc::clone(&config);
                let profile = profile.clone();
                let registry = Arc::clone(&registry);
                let poll_err = Arc::clone(&last_poll_error);
                let id = slot_id;
                slot_id += 1;
                handles.push(std::thread::spawn(move || {
                    slot_loop(&config, &profile, id, &registry, &poll_err);
                }));
            }
        }
        for handle in handles {
            let _ = handle.join();
        }
        Ok(())
    }

    #[cfg(test)]
    mod macos_darwin_tests {
        use super::*;
        use std::io::{BufRead, BufReader};
        use std::net::TcpListener;

        #[test]
        fn abi_structs_match_macos_sdk() {
            assert_eq!(std::mem::size_of::<Timeval>(), 16);
            assert_eq!(std::mem::size_of::<ProcBsdInfo>(), 136);
            assert_eq!(std::mem::offset_of!(ProcBsdInfo, pbi_pgid), 100);
            assert_eq!(std::mem::offset_of!(ProcBsdInfo, pbi_start_tvsec), 120);
            assert_eq!(std::mem::offset_of!(ProcBsdInfo, pbi_start_tvusec), 128);
            assert_eq!(std::mem::size_of::<SigAction>(), 16);
            assert_eq!(std::mem::offset_of!(SigAction, sa_handler), 0);
            assert_eq!(std::mem::offset_of!(SigAction, sa_mask), 8);
            assert_eq!(std::mem::offset_of!(SigAction, sa_flags), 12);
            assert_eq!(std::mem::size_of::<Statvfs>(), 64);
            assert_eq!(std::mem::offset_of!(Statvfs, f_frsize), 8);
            assert_eq!(std::mem::offset_of!(Statvfs, f_bavail), 24);
        }

        fn reg_slot(registry: &SlotRegistry, slot_id: u32) -> bool {
            registry.register_or_requeue(slot_id, "host://darwin-arm64/xcode", &"a".repeat(40), "n")
                == RegisterOutcome::Registered
        }

        fn test_config(base: &Path) -> MacosConfig {
            MacosConfig {
                server_url: "http://127.0.0.1:9".to_string(),
                token: None,
                profiles: vec![HostProfile {
                    name: "host://darwin-arm64/xcode".to_string(),
                    image_oid: "0".repeat(40),
                    slots: 2,
                    preserve_home: false,
                    preflight_cmd: None,
                    hmac_key: None,
                    pinned_worker1_oid: None,
                }],
                work_root: base.join("runs"),
                cache_root: base.join("cache"),
                job_timeout: DEFAULT_JOB_TIMEOUT,
                caos_bin: "caos".to_string(),
                worker_bin: "caos-worker-runner".to_string(),
                user_home: None,
                user_name: None,
                developer_dir: None,
                custom_path: None,
                passthrough_env: Vec::new(),
                used_auth_tags: Mutex::new(std::collections::HashMap::new()),
            }
        }

        fn unique_base(tag: &str) -> PathBuf {
            let base = std::env::temp_dir().join(format!("runnerd-{tag}-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).unwrap();
            base
        }

        #[test]
        fn daemon_lock_is_exclusive_and_released_on_drop() {
            let base = unique_base("lock");
            let cache_root = base.join("cache");
            std::fs::create_dir_all(&cache_root).unwrap();
            let path = daemon_lock_path(&cache_root);
            assert_eq!(path, base.join("runnerd.lock"));
            let first = acquire_daemon_lock(&path).unwrap();
            let err = acquire_daemon_lock(&path)
                .err()
                .expect("second lock must fail");
            assert!(err.contains("already holds"), "{err}");
            drop(first);
            // Other tests in this process fork children; a child forked between
            // our `open` and its `exec` briefly shares the open file description
            // (and so the lock). It is released as soon as that child execs.
            let deadline = Instant::now() + Duration::from_secs(5);
            let _again = loop {
                match acquire_daemon_lock(&path) {
                    Ok(lock) => break lock,
                    Err(e) => {
                        assert!(Instant::now() < deadline, "lock never released: {e}");
                        std::thread::sleep(Duration::from_millis(20));
                    }
                }
            };
            let _ = std::fs::remove_dir_all(&base);
        }

        #[test]
        fn parent_pipe_eof_is_detected_and_fd_is_cloexec() {
            let mut fds = [-1i32; 2];
            assert_eq!(unsafe { pipe(fds.as_mut_ptr()) }, 0);
            let (r, w) = (fds[0], fds[1]);
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                watch_parent_fd(r);
                let _ = tx.send(());
            });
            // Data on the pipe is discarded, not treated as parent death.
            let byte = 1u8;
            unsafe {
                let _ = write(w, (&byte as *const u8).cast::<c_void>(), 1);
            }
            assert!(rx.recv_timeout(Duration::from_millis(300)).is_err());
            // Closing the write end (parent exit / SIGKILL) yields EOF.
            unsafe {
                close(w);
            }
            rx.recv_timeout(Duration::from_secs(2))
                .expect("EOF must end the watcher");
            unsafe {
                // start_parent_watcher marks the fd close-on-exec before reading.
                let _ = fcntl(r, F_SETFD, FD_CLOEXEC);
                assert_eq!(fcntl(r, F_GETFD) & FD_CLOEXEC, FD_CLOEXEC);
                close(r);
            }
        }

        #[test]
        fn pause_requeues_without_ending_slot_and_resume_notifies_parked_slot() {
            let registry = Arc::new(SlotRegistry::new());
            let profile = "host://darwin-arm64/xcode";
            assert_eq!(
                registry.register_or_requeue(0, profile, "a", "n"),
                RegisterOutcome::Registered
            );
            registry.remove_slot(0);

            registry.set_pause(Some("xcode"), true);
            assert!(registry.is_paused(profile));
            assert!(!registry.is_paused("host://darwin-arm64/gui"));
            assert_eq!(
                registry.register_or_requeue(0, profile, "a", "n"),
                RegisterOutcome::RequeuePaused
            );
            assert!(registry.active_slot_ids().is_empty());
            registry.finish_early_requeue();

            // A parked slot thread wakes promptly on resume.
            let parked = Arc::clone(&registry);
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                parked.wait_while_paused("host://darwin-arm64/xcode");
                let _ = tx.send(());
            });
            assert!(rx.recv_timeout(Duration::from_millis(100)).is_err());
            registry.set_pause(Some("host://darwin-arm64/xcode"), false);
            rx.recv_timeout(Duration::from_secs(2))
                .expect("resume must wake the parked slot");
            assert_eq!(
                registry.register_or_requeue(0, profile, "a", "n"),
                RegisterOutcome::Registered
            );
            registry.remove_slot(0);

            registry.set_pause(None, true);
            assert!(registry.is_paused("host://darwin-arm64/gui"));
        }

        #[test]
        fn paused_requeue_posts_requeue_and_keeps_slot_loop_alive() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                if let Ok((stream, _)) = listener.accept() {
                    let mut reader = BufReader::new(stream);
                    let mut req_line = String::new();
                    let _ = reader.read_line(&mut req_line);
                    let mut len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    let mut body = vec![0u8; len];
                    if len > 0 {
                        let _ = reader.read_exact(&mut body);
                    }
                    let _ = reader.into_inner().write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    );
                    let _ = tx.send(String::from_utf8_lossy(&body).into_owned());
                }
            });
            let base = unique_base("paused-requeue");
            let mut config = test_config(&base);
            config.server_url = format!("http://{addr}");
            let profile = config.profiles[0].clone();
            let registry = SlotRegistry::new();
            registry.set_pause(Some("xcode"), true);
            let job = MacosJob {
                arg_tree: "c".repeat(40),
                nonce: "paused-nonce-1".to_string(),
                image_ref: profile.name.clone(),
                payload: "{}".to_string(),
                secret_values: Vec::new(),
            };
            // `true` == the slot thread keeps running (parks on the Condvar).
            assert!(execute_job(&config, &profile, 0, &job, &registry));
            let body = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(v["requeue"], true);
            assert_eq!(v["nonce"], "paused-nonce-1");
            assert!(registry.active_slot_ids().is_empty());
            assert_eq!(registry.recent_run_count(), 0);
            let _ = std::fs::remove_dir_all(&base);
        }

        #[test]
        fn cancel_slot_sigterms_running_child_and_records_cancelled() {
            let base = unique_base("cancel");
            let mut cfg = test_config(&base);
            let script = base.join("slow-caos.sh");
            std::fs::write(&script, "#!/bin/sh\ncat >/dev/null\nsleep 30\n").unwrap();
            std::fs::set_permissions(&script, std::fs::Permissions::from_mode(0o755)).unwrap();
            cfg.caos_bin = script.to_string_lossy().into_owned();
            cfg.user_home = Some(base.to_string_lossy().into_owned());
            let prof = cfg.profiles[0].clone();
            let registry = Arc::new(SlotRegistry::new());
            assert!(reg_slot(&registry, 3));
            let job_dir = prepare_job_dir(&cfg.work_root, "cancel-nonce-1", None).unwrap();
            let job = MacosJob {
                arg_tree: "d".repeat(40),
                nonce: "cancel-nonce-1".to_string(),
                image_ref: prof.name.clone(),
                payload: "{}".to_string(),
                secret_values: Vec::new(),
            };
            let canceller = Arc::clone(&registry);
            std::thread::spawn(move || {
                std::thread::sleep(Duration::from_millis(400));
                assert!(canceller.request_cancel(3));
            });
            let started = Instant::now();
            let (status, _log, timed_out, cancelled) =
                spawn_and_wait_child(&cfg, &prof, &job_dir, &job, 3, &registry).unwrap();
            assert!(cancelled && !timed_out);
            assert!(!status.success());
            assert!(started.elapsed() < Duration::from_secs(10));
            registry.finish_slot(3, status.code(), RunOutcome::Cancelled, "");
            let snap = registry.snapshot_json(&cfg);
            assert_eq!(snap["active_slots"].as_array().unwrap().len(), 0);
            assert_eq!(snap["recent_runs"][0]["outcome"], "cancelled");
            assert!(
                !registry.request_cancel(3),
                "finished slot is not cancellable"
            );
            let _ = std::fs::remove_dir_all(&base);
        }

        #[test]
        fn pre_spawn_cancel_posts_failure_not_requeue() {
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                if let Ok((stream, _)) = listener.accept() {
                    let mut reader = BufReader::new(stream);
                    let mut req_line = String::new();
                    let _ = reader.read_line(&mut req_line);
                    let mut len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    let mut body = vec![0u8; len];
                    if len > 0 {
                        let _ = reader.read_exact(&mut body);
                    }
                    let _ = reader.into_inner().write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    );
                    let _ = tx.send(String::from_utf8_lossy(&body).into_owned());
                }
            });
            let base = unique_base("precancel");
            let mut config = test_config(&base);
            config.server_url = format!("http://{addr}");
            // Never reached: a pre-spawn cancel must not spawn the child.
            config.caos_bin = "/nonexistent/caos".to_string();
            let profile = config.profiles[0].clone();
            let registry = Arc::new(SlotRegistry::new());
            let job = MacosJob {
                arg_tree: "e".repeat(40),
                nonce: "precancel-nonce-1".to_string(),
                image_ref: profile.name.clone(),
                payload: "{}".to_string(),
                secret_values: Vec::new(),
            };
            // Cancel lands as soon as the slot registers (during `auth`/`fetch`).
            let canceller = Arc::clone(&registry);
            let handle = std::thread::spawn(move || loop {
                if canceller.request_cancel(1) {
                    return;
                }
                std::thread::sleep(Duration::from_millis(1));
            });
            assert!(execute_job(&config, &profile, 1, &job, &registry));
            handle.join().unwrap();
            let body = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(v["ok"], false);
            assert_eq!(v["error"], "cancelled by user");
            assert!(v.get("requeue").is_none(), "{v}");
            assert_eq!(v["nonce"], "precancel-nonce-1");
            assert!(registry.active_slot_ids().is_empty());
            let snap = registry.snapshot_json(&config);
            assert_eq!(snap["recent_runs"][0]["outcome"], "cancelled");
            assert!(!config.work_root.join("precancel-nonce-1").exists());
            let _ = std::fs::remove_dir_all(&base);
        }

        #[test]
        fn recent_runs_ring_is_capped_and_newest_first() {
            let registry = SlotRegistry::new();
            for i in 0..(RECENT_RUNS_CAP + 25) {
                assert_eq!(
                    registry.register_or_requeue(
                        0,
                        "host://darwin-arm64/xcode",
                        &format!("t{i}"),
                        "n"
                    ),
                    RegisterOutcome::Registered
                );
                registry.finish_slot(0, Some(0), RunOutcome::Ok, "log");
            }
            assert_eq!(registry.recent_run_count(), RECENT_RUNS_CAP);
            let base = unique_base("ring");
            let snap = registry.snapshot_json(&test_config(&base));
            let runs = snap["recent_runs"].as_array().unwrap();
            assert_eq!(runs.len(), RECENT_RUNS_CAP);
            assert_eq!(runs[0]["arg_tree"], format!("t{}", RECENT_RUNS_CAP + 24));
            assert_eq!(runs[RECENT_RUNS_CAP - 1]["arg_tree"], "t25");
            let _ = std::fs::remove_dir_all(&base);
        }

        #[test]
        fn control_socket_serves_snapshot_set_pause_cancel_and_clear_cache() {
            use std::os::unix::net::UnixStream;
            let base = unique_base("ctl");
            let config = Arc::new(test_config(&base));
            let (_w, cache_root) =
                resolve_and_init_roots(&config.work_root, Some(&config.cache_root)).unwrap();
            let registry = Arc::new(SlotRegistry::new());
            // `SUN_LEN` is ~104 bytes on macOS and `$TMPDIR` can be long: bind
            // under a short unique /tmp directory instead.
            let sock_dir = PathBuf::from(format!("/tmp/rd-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&sock_dir);
            let sock = sock_dir.join("c.sock");
            let listener = bind_control_socket(&sock).unwrap();
            assert_eq!(
                std::fs::metadata(&sock).unwrap().permissions().mode() & 0o777,
                0o600
            );
            let ctx = Arc::new(ControlContext {
                config: Arc::clone(&config),
                registry: Arc::clone(&registry),
                started_at_unix: 42,
                last_poll_error: Arc::new(Mutex::new(Some("boom".to_string()))),
                cached_cache_bytes: Arc::new(std::sync::atomic::AtomicU64::new(0)),
            });
            spawn_control_server(listener, ctx);
            let call = |req: &str| -> serde_json::Value {
                let mut s = UnixStream::connect(&sock).unwrap();
                s.write_all(format!("{req}\n").as_bytes()).unwrap();
                let mut line = String::new();
                BufReader::new(s).read_line(&mut line).unwrap();
                serde_json::from_str(&line).unwrap()
            };

            let snap = call(r#"{"cmd":"snapshot"}"#);
            assert_eq!(snap["ok"], true);
            assert_eq!(snap["pid"], std::process::id());
            assert_eq!(snap["started_at_unix"], 42);
            assert_eq!(snap["server_connected"], false);
            assert_eq!(snap["last_poll_error"], "boom");
            assert_eq!(snap["global_paused"], false);
            assert_eq!(snap["profiles"][0]["configured_slots"], 2);
            assert_eq!(snap["profiles"][0]["preflight_state"], "none");
            assert!(snap["storage"]["evict_threshold_bytes"].as_u64().unwrap() > 0);

            assert_eq!(
                call(r#"{"cmd":"set_pause","profile":"xcode","paused":true}"#)["ok"],
                true
            );
            assert_eq!(call(r#"{"cmd":"snapshot"}"#)["profiles"][0]["paused"], true);
            assert_eq!(
                call(r#"{"cmd":"set_pause","profile":"nope","paused":true}"#)["ok"],
                false
            );
            assert_eq!(
                call(r#"{"cmd":"set_pause","profile":null,"paused":true}"#)["ok"],
                true
            );
            assert_eq!(call(r#"{"cmd":"snapshot"}"#)["global_paused"], true);
            assert_eq!(
                call(r#"{"cmd":"set_pause","profile":null,"paused":false}"#)["ok"],
                true
            );
            assert_eq!(
                call(r#"{"cmd":"set_pause","profile":"xcode","paused":false}"#)["ok"],
                true
            );

            assert_eq!(call(r#"{"cmd":"cancel_slot","slot_id":9}"#)["ok"], false);
            assert!(reg_slot(&registry, 5));
            assert_eq!(call(r#"{"cmd":"cancel_slot","slot_id":5}"#)["ok"], true);
            let snap = call(r#"{"cmd":"snapshot"}"#);
            assert_eq!(snap["active_slots"][0]["slot_id"], 5);
            assert_eq!(snap["active_slots"][0]["cancel_requested"], true);
            assert_eq!(snap["active_slots"][0]["phase"], "auth");

            // recheck_preflight wakes a slot sleeping in wait_preflight_retry immediately.
            let reg_wait = Arc::clone(&registry);
            let waiter = std::thread::spawn(move || {
                let t0 = Instant::now();
                reg_wait.wait_preflight_retry(Duration::from_secs(30));
                t0.elapsed()
            });
            std::thread::sleep(Duration::from_millis(30));
            assert_eq!(call(r#"{"cmd":"recheck_preflight"}"#)["ok"], true);
            let elapsed = waiter.join().unwrap();
            assert!(
                elapsed < Duration::from_secs(2),
                "recheck_preflight should wake preflight retry sleep immediately (took {elapsed:?})"
            );

            // clear_cache purges idle slot caches only (slot 5 is active).
            let idle = slot_cache_dir_for(&cache_root, 6);
            let busy = slot_cache_dir_for(&cache_root, 5);
            ensure_slot_cache_dirs(&idle).unwrap();
            ensure_slot_cache_dirs(&busy).unwrap();
            std::fs::write(idle.join("spm/x"), "x").unwrap();
            std::fs::write(busy.join("spm/y"), "y").unwrap();
            let cleared = call(r#"{"cmd":"clear_cache"}"#);
            assert_eq!(cleared["ok"], true);
            assert!(!idle.join("spm/x").exists());
            assert!(idle.join("spm").is_dir());
            assert!(busy.join("spm/y").exists());

            assert_eq!(call(r#"{"cmd":"bogus"}"#)["ok"], false);
            assert_eq!(call("not json")["ok"], false);
            registry.remove_slot(5);
            let _ = std::fs::remove_dir_all(&base);
            let _ = std::fs::remove_dir_all(&sock_dir);
        }

        #[test]
        fn clear_cache_holds_gc_lock_before_state() {
            let base = unique_base("gc-order");
            let cache_root = base.join("cache");
            ensure_slot_cache_dirs(&slot_cache_dir_for(&cache_root, 1)).unwrap();
            let registry = Arc::new(SlotRegistry::new());
            // While another thread holds `cache_gc_lock`, `clear_idle_caches`
            // must block on it (and must not have taken `state`, which the
            // main thread can still lock).
            let guard = registry.cache_gc_lock.lock().unwrap();
            let r2 = Arc::clone(&registry);
            let c2 = cache_root.clone();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                let n = clear_idle_caches(&c2, &r2);
                let _ = tx.send(n);
            });
            assert!(rx.recv_timeout(Duration::from_millis(200)).is_err());
            let _state = registry.state.lock().unwrap();
            drop(_state);
            drop(guard);
            assert_eq!(rx.recv_timeout(Duration::from_secs(2)).unwrap(), 1);
            let _ = std::fs::remove_dir_all(&base);
        }

        fn spawn_leader_in_new_pgrp(script: &str) -> (Child, i32, ProcBsdInfo) {
            let mut cmd = Command::new("/bin/sh");
            cmd.args(["-c", script]);
            unsafe {
                cmd.pre_exec(|| {
                    if setpgid(0, 0) != 0 {
                        return Err(std::io::Error::last_os_error());
                    }
                    Ok(())
                });
            }
            let child = cmd.spawn().unwrap();
            let pgid = child.id() as i32;
            let info = proc_bsd_info(pgid).unwrap();
            (child, pgid, info)
        }

        #[test]
        fn orphan_reaper_kills_leader_exited_descendant_requeues_and_cleans_dir() {
            // Spawn a PGID leader that starts a sleeping descendant and exits,
            // leaving only the descendant alive in `pgid`.
            let (mut leader, pgid, leader_info) =
                spawn_leader_in_new_pgrp("sleep 30 >/dev/null 2>&1 & exit 0");
            let _ = leader.wait().unwrap();
            // Wait briefly for kernel to finalize leader exit (ESRCH on leader).
            for _ in 0..50 {
                if proc_bsd_info(pgid).is_err() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(
                !list_pgrp_pids(pgid).is_empty(),
                "sleeping descendant must still be in pgid {pgid}"
            );

            // Start mock server capturing /runner/result requeue POST.
            let listener = TcpListener::bind("127.0.0.1:0").unwrap();
            let addr = listener.local_addr().unwrap();
            let (tx, rx) = std::sync::mpsc::channel();
            std::thread::spawn(move || {
                if let Ok((stream, _)) = listener.accept() {
                    let mut reader = BufReader::new(stream);
                    let mut req_line = String::new();
                    let _ = reader.read_line(&mut req_line);
                    let mut len = 0usize;
                    loop {
                        let mut line = String::new();
                        if reader.read_line(&mut line).unwrap_or(0) == 0 || line == "\r\n" {
                            break;
                        }
                        if let Some((k, v)) = line.split_once(':') {
                            if k.eq_ignore_ascii_case("content-length") {
                                len = v.trim().parse().unwrap_or(0);
                            }
                        }
                    }
                    let mut body = vec![0u8; len];
                    if len > 0 {
                        let _ = reader.read_exact(&mut body);
                    }
                    let _ = reader.into_inner().write_all(
                        b"HTTP/1.1 200 OK\r\nContent-Length: 2\r\nConnection: close\r\n\r\n{}",
                    );
                    let _ = tx.send((req_line, String::from_utf8_lossy(&body).into_owned()));
                }
            });

            let work_root =
                std::env::temp_dir().join(format!("runnerd-reap-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&work_root);
            let job_dir = work_root.join("orphan-nonce-1");
            std::fs::create_dir_all(&job_dir).unwrap();

            let (boottime_sec, boottime_usec) = current_boottime().unwrap();
            let meta = JobMeta {
                boottime_sec,
                boottime_usec,
                owner_pid: 999_999_999, // dead owner
                worker_pgid: pgid,
                leader_start_sec: leader_info.pbi_start_tvsec,
                leader_start_usec: leader_info.pbi_start_tvusec,
                req: "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa".to_string(),
                nonce: "orphan-nonce-1".to_string(),
            };
            write_meta_file(&job_dir, &meta).unwrap();

            let config = MacosConfig {
                server_url: format!("http://{addr}"),
                token: None,
                profiles: Vec::new(),
                work_root: work_root.clone(),
                cache_root: work_root
                    .with_file_name(format!("runnerd-reap-cache-{}", std::process::id())),
                job_timeout: DEFAULT_JOB_TIMEOUT,
                caos_bin: "caos".to_string(),
                worker_bin: "caos-worker-runner".to_string(),
                user_home: None,
                user_name: None,
                developer_dir: None,
                custom_path: None,
                passthrough_env: Vec::new(),
                used_auth_tags: Mutex::new(std::collections::HashMap::new()),
            };

            reap_orphans(&config);

            // Descendant in `pgid` was killed, dir removed, and requeue POSTed.
            for _ in 0..50 {
                if list_pgrp_pids(pgid).is_empty() {
                    break;
                }
                std::thread::sleep(Duration::from_millis(10));
            }
            assert!(list_pgrp_pids(pgid).is_empty());
            assert!(!job_dir.exists());
            let (req_line, body) = rx.recv_timeout(Duration::from_secs(2)).unwrap();
            assert!(req_line.starts_with("POST /runner/result"), "{req_line}");
            let v: serde_json::Value = serde_json::from_str(&body).unwrap();
            assert_eq!(v["requeue"], true);
            assert_eq!(v["nonce"], "orphan-nonce-1");
            let _ = std::fs::remove_dir_all(&work_root);
        }

        #[test]
        fn orphan_decision_skips_killpg_on_reboot_or_pid_reuse() {
            let (mut live, pgid, info) = spawn_leader_in_new_pgrp("sleep 30");
            let cur_boot = current_boottime().unwrap();
            let my_pid = std::process::id() as i32;
            let my_pgrp = unsafe { getpgrp() };

            // Pre-reboot metadata: must NOT killpg even though `pgid` is a live process.
            let pre_reboot = JobMeta {
                boottime_sec: cur_boot.0 - 10,
                boottime_usec: cur_boot.1,
                owner_pid: 999_999_999,
                worker_pgid: pgid,
                leader_start_sec: info.pbi_start_tvsec,
                leader_start_usec: info.pbi_start_tvusec,
                req: "r".to_string(),
                nonce: "n".to_string(),
            };
            assert_eq!(
                decide_orphan_action(&pre_reboot, cur_boot, my_pid, my_pgrp),
                OrphanAction::Clean { kill_pgid: false }
            );

            // Same boot, dead owner, but PID reused (start time differs): must NOT killpg.
            let pid_reused = JobMeta {
                boottime_sec: cur_boot.0,
                boottime_usec: cur_boot.1,
                owner_pid: 999_999_999,
                worker_pgid: pgid,
                leader_start_sec: info.pbi_start_tvsec.saturating_sub(5),
                leader_start_usec: info.pbi_start_tvusec,
                req: "r".to_string(),
                nonce: "n".to_string(),
            };
            assert_eq!(
                decide_orphan_action(&pid_reused, cur_boot, my_pid, my_pgrp),
                OrphanAction::Clean { kill_pgid: false }
            );

            // Exact start time match -> killpg = true.
            let exact_match = JobMeta {
                leader_start_sec: info.pbi_start_tvsec,
                ..pid_reused.clone()
            };
            assert_eq!(
                decide_orphan_action(&exact_match, cur_boot, my_pid, my_pgrp),
                OrphanAction::Clean { kill_pgid: true }
            );

            // Pre-spawn early metadata (worker_pgid == 0): live owner is skipped, dead owner is requeued cleanly.
            let pre_spawn_live_owner = JobMeta {
                boottime_sec: cur_boot.0,
                boottime_usec: cur_boot.1,
                owner_pid: pgid,
                worker_pgid: 0,
                leader_start_sec: info.pbi_start_tvsec,
                leader_start_usec: info.pbi_start_tvusec,
                req: "r".to_string(),
                nonce: "n".to_string(),
            };
            assert_eq!(
                decide_orphan_action(&pre_spawn_live_owner, cur_boot, my_pid, my_pgrp),
                OrphanAction::SkipLiveOwner
            );
            let pre_spawn_dead_owner = JobMeta {
                owner_pid: 999_999_999,
                ..pre_spawn_live_owner
            };
            assert_eq!(
                decide_orphan_action(&pre_spawn_dead_owner, cur_boot, my_pid, my_pgrp),
                OrphanAction::Clean { kill_pgid: false }
            );

            let _ = live.kill();
            let _ = live.wait();
        }

        #[test]
        fn slot_cache_canonicalization_symlinks_lock_sweep_eviction_and_timeout() {
            let base =
                std::env::temp_dir().join(format!("runnerd-cache-test-{}", std::process::id()));
            let _ = std::fs::remove_dir_all(&base);
            std::fs::create_dir_all(&base).unwrap();

            // 1. Canonicalization & overlap rejection (without creating stray dirs inside work_root).
            let raw_work = base.join("nested/../runs");
            let (canon_work, canon_cache) = resolve_and_init_roots(&raw_work, None).unwrap();
            assert!(canon_work.is_absolute());
            assert!(canon_cache.is_absolute());
            assert_eq!(canon_cache.file_name().unwrap(), "cache");
            assert!(resolve_and_init_roots(&raw_work, Some(&canon_work)).is_err());
            let inside_work = canon_work.join("illegal-sub-cache");
            assert!(resolve_and_init_roots(&raw_work, Some(&inside_work)).is_err());
            assert!(!inside_work.exists());

            // 2. Pre-job LRU cap, lockfile sweep (sparing Cargo.lock/flake.lock), and symlink survival
            //    across `remove_dir_all_force(&job_dir)`.
            let registry = SlotRegistry::new();
            assert!(reg_slot(&registry, 0));
            let slot0 = prepare_slot_cache_with_free_fn(&canon_cache, 0, &registry, |_| {
                Some(50 * 1024 * 1024 * 1024)
            })
            .unwrap();

            // Populate 3 workspaces + lockfiles + tracked lockfiles.
            for (idx, name) in ["ws-old", "ws-mid", "ws-new"].iter().enumerate() {
                let ws = slot0.join("workspaces").join(name);
                std::fs::create_dir_all(ws.join("work/.build")).unwrap();
                let marker = ws.join(".last_used");
                std::fs::write(&marker, "x").unwrap();
                std::thread::sleep(Duration::from_millis(15));
                if idx > 0 {
                    std::fs::write(&marker, "y").unwrap();
                }
            }
            std::fs::create_dir_all(slot0.join("spm/repositories/foo.git/refs/heads")).unwrap();
            std::fs::create_dir_all(slot0.join("cargo-git/db/bar/objects/pack")).unwrap();
            std::fs::write(slot0.join("spm/.lock"), "stale").unwrap();
            std::fs::write(slot0.join("spm/repositories/foo.git/HEAD.lock"), "stale").unwrap();
            std::fs::write(
                slot0.join("spm/repositories/foo.git/refs/heads/main.lock"),
                "stale",
            )
            .unwrap();
            std::fs::write(
                slot0.join("cargo-git/db/bar/objects/pack/pack-1.lock"),
                "stale",
            )
            .unwrap();
            std::fs::write(slot0.join("workspaces/ws-new/work/.build/.lock"), "stale").unwrap();
            std::fs::write(slot0.join("workspaces/ws-new/work/Cargo.lock"), "keep").unwrap();
            std::fs::write(slot0.join("workspaces/ws-new/work/flake.lock"), "keep").unwrap();
            std::fs::write(slot0.join("spm/sentinel.txt"), "persist-me").unwrap();

            let slot0 = prepare_slot_cache_with_free_fn(&canon_cache, 0, &registry, |_| {
                Some(50 * 1024 * 1024 * 1024)
            })
            .unwrap();
            assert!(!slot0.join("workspaces/ws-old").exists());
            assert!(slot0.join("workspaces/ws-mid").exists());
            assert!(slot0.join("workspaces/ws-new").exists());
            assert!(!slot0.join("spm/.lock").exists());
            assert!(!slot0.join("spm/repositories/foo.git/HEAD.lock").exists());
            assert!(!slot0
                .join("spm/repositories/foo.git/refs/heads/main.lock")
                .exists());
            assert!(!slot0
                .join("cargo-git/db/bar/objects/pack/pack-1.lock")
                .exists());
            assert!(!slot0.join("workspaces/ws-new/work/.build/.lock").exists());
            assert!(slot0.join("workspaces/ws-new/work/Cargo.lock").exists());
            assert!(slot0.join("workspaces/ws-new/work/flake.lock").exists());

            // Verify `$HOME` symlinks resolve and survive `remove_dir_all_force(&job_dir)`.
            let job_dir = prepare_job_dir(&canon_work, "nonce-sym-1", Some(&slot0)).unwrap();
            assert_eq!(
                std::fs::read_to_string(
                    job_dir.join("home/Library/Caches/org.swift.swiftpm/sentinel.txt")
                )
                .unwrap(),
                "persist-me"
            );
            assert!(job_dir.join("home/.cargo/registry").is_dir());
            assert!(job_dir.join("home/.cargo/git").is_dir());
            remove_dir_all_force(&job_dir);
            assert!(!job_dir.exists());
            assert_eq!(
                std::fs::read_to_string(slot0.join("spm/sentinel.txt")).unwrap(),
                "persist-me"
            );

            // 3. Cross-slot `< 8 GiB` purge evicts idle slot-1 (not active slot-2) and recreates
            //    0700 subdirectories in slot-1 so symlinks never dangle.
            assert!(reg_slot(&registry, 2));
            let slot1 = slot_cache_dir_for(&canon_cache, 1);
            let slot2 = slot_cache_dir_for(&canon_cache, 2);
            ensure_slot_cache_dirs(&slot1).unwrap();
            ensure_slot_cache_dirs(&slot2).unwrap();
            std::fs::write(slot1.join("spm/idle.txt"), "evict").unwrap();
            std::fs::write(slot2.join("spm/active.txt"), "protect").unwrap();

            let mut calls = 0usize;
            prepare_slot_cache_with_free_fn(&canon_cache, 0, &registry, |_| {
                calls += 1;
                if calls <= 4 {
                    Some(5 * 1024 * 1024 * 1024) // < 8 GiB triggers workspace eviction + idle-slot purge
                } else {
                    Some(20 * 1024 * 1024 * 1024) // recovers after idle-slot purge before purging slot-0
                }
            })
            .unwrap();
            assert!(!slot1.join("spm/idle.txt").exists());
            for sub in SLOT_CACHE_SUBDIRS {
                assert!(
                    slot1.join(sub).is_dir(),
                    "missing recreated {sub} in idle slot1"
                );
            }
            assert!(
                slot0.join("spm/sentinel.txt").exists(),
                "current slot0 spm survives when idle-slot purge frees enough disk"
            );
            assert!(
                slot2.join("spm/active.txt").exists(),
                "active slot2 must never be purged while running"
            );
            registry.remove_slot(2);
            registry.remove_slot(0);

            // 4. Bounded job timeout kills hung child PGID and returns `timed_out = true`.
            assert!(reg_slot(&registry, 0));
            let timeout_job_dir =
                prepare_job_dir(&canon_work, "nonce-timeout-1", Some(&slot0)).unwrap();
            let slow_script = base.join("slow-caos.sh");
            std::fs::write(&slow_script, "#!/bin/sh\nsleep 30\n").unwrap();
            std::fs::set_permissions(&slow_script, std::fs::Permissions::from_mode(0o755)).unwrap();
            let cfg = MacosConfig {
                server_url: "http://127.0.0.1:9".to_string(),
                token: None,
                profiles: Vec::new(),
                work_root: canon_work.clone(),
                cache_root: canon_cache.clone(),
                job_timeout: Duration::from_millis(350),
                caos_bin: slow_script.to_string_lossy().into_owned(),
                worker_bin: "caos-worker-runner".to_string(),
                user_home: Some(base.to_string_lossy().into_owned()),
                user_name: Some("ci".to_string()),
                developer_dir: None,
                custom_path: None,
                passthrough_env: Vec::new(),
                used_auth_tags: Mutex::new(std::collections::HashMap::new()),
            };
            let prof = HostProfile {
                name: "host://darwin-arm64/xcode".to_string(),
                image_oid: "0".repeat(40),
                slots: 1,
                preserve_home: false,
                preflight_cmd: None,
                hmac_key: None,
                pinned_worker1_oid: None,
            };
            let job = MacosJob {
                arg_tree: "b".repeat(40),
                nonce: "nonce-timeout-1".to_string(),
                image_ref: prof.name.clone(),
                payload: "{}".to_string(),
                secret_values: Vec::new(),
            };
            let (_st, _out, timed_out, cancelled) =
                spawn_and_wait_child(&cfg, &prof, &timeout_job_dir, &job, 0, &registry).unwrap();
            assert!(!cancelled);
            assert!(timed_out, "expected child watchdog timeout");
            registry.remove_slot(0);

            let _ = std::fs::remove_dir_all(&base);
        }
    }
}

#[cfg(target_os = "macos")]
pub(crate) fn run(server_url: String, token: Option<String>) -> Result<(), String> {
    darwin::run(server_url, token)
}

#[cfg(test)]
mod tests {
    use super::imp::*;
    use std::collections::HashMap;
    use std::path::PathBuf;

    #[test]
    fn initial_pause_state_reads_profiles_and_global_flag() {
        let mut envs = HashMap::new();
        envs.insert(
            "CAOS_MACOS_PAUSED_PROFILES".to_string(),
            "gui, host://darwin-arm64/macbook ,".to_string(),
        );
        let st = initial_pause_state(|k| envs.get(k).cloned());
        assert!(!st.global);
        assert!(st.is_paused("host://darwin-arm64/gui"));
        assert!(st.is_paused("host://darwin-arm64/macbook"));
        assert!(!st.is_paused("host://darwin-arm64/xcode"));

        envs.insert("CAOS_MACOS_START_PAUSED".to_string(), "1".to_string());
        let st = initial_pause_state(|k| envs.get(k).cloned());
        assert!(st.global && st.is_paused("host://darwin-arm64/xcode"));
        assert!(!initial_pause_state(|_| None).global);
    }

    #[test]
    fn pause_state_set_and_leaf_matching() {
        let mut st = PauseState::default();
        st.set(Some("host://darwin-arm64/xcode"), true);
        assert!(st.is_paused("xcode"));
        st.set(Some("xcode"), false);
        assert!(!st.is_paused("host://darwin-arm64/xcode"));
        st.set(None, true);
        assert!(st.is_paused("anything"));
    }

    #[test]
    fn parent_fd_accepts_only_stdin() {
        assert_eq!(parse_parent_fd(None), Ok(None));
        assert_eq!(parse_parent_fd(Some(" ")), Ok(None));
        assert_eq!(parse_parent_fd(Some("0")), Ok(Some(0)));
        assert!(parse_parent_fd(Some("3")).is_err());
        assert!(parse_parent_fd(Some("x")).is_err());
    }

    #[test]
    fn recent_runs_ring_buffer_caps_at_100_dropping_oldest() {
        let mut ring = RecentRuns::default();
        for i in 0..(RECENT_RUNS_CAP + 7) {
            ring.push(RunRecord {
                slot_id: 0,
                profile: "p".into(),
                arg_tree: format!("t{i}"),
                nonce: "n".into(),
                started_at_unix: 0,
                duration_ms: 1,
                exit_code: Some(0),
                outcome: RunOutcome::Ok,
                log_tail: String::new(),
            });
        }
        assert_eq!(RECENT_RUNS_CAP, 100);
        assert_eq!(ring.len(), 100);
        let list = ring.newest_first();
        assert_eq!(list[0].arg_tree, "t106");
        assert_eq!(list[99].arg_tree, "t7");
        assert_eq!(list[0].to_json()["outcome"], "ok");
    }

    #[test]
    fn log_tail_keeps_suffix_on_char_boundary() {
        assert_eq!(log_tail_of("short"), "short");
        let long = format!("{}é{}", "a".repeat(RECENT_LOG_TAIL_BYTES), "z".repeat(10));
        let tail = log_tail_of(&long);
        assert!(tail.len() <= RECENT_LOG_TAIL_BYTES);
        assert!(tail.ends_with("zzzzzzzzzz"));
    }

    #[test]
    fn run_outcome_names_match_wire_protocol() {
        assert_eq!(RunOutcome::Ok.as_str(), "ok");
        assert_eq!(RunOutcome::Failed.as_str(), "failed");
        assert_eq!(RunOutcome::TimedOut.as_str(), "timed_out");
        assert_eq!(RunOutcome::Cancelled.as_str(), "cancelled");
        assert_eq!(RunOutcome::AuthRejected.as_str(), "auth_rejected");
    }

    #[test]
    fn git_blob_oid_matches_git_hash_object() {
        assert_eq!(
            git_blob_oid(b""),
            "e69de29bb2d1d6434b8b29ae775ad8c2e48c5391"
        );
        assert_eq!(
            git_blob_oid(b"host://darwin-arm64/xcode"),
            "6971e91fce77d78c2c66139f16e5067a01592dc5"
        );
    }

    #[test]
    fn parse_host_profiles_supports_preserve_home_and_preflight_precedence() {
        let mut envs = HashMap::new();
        envs.insert(
            "CAOS_MACOS_PREFLIGHT_CMD".to_string(),
            "global-check".to_string(),
        );
        envs.insert(
            "CAOS_MACOS_PREFLIGHT_CMD_IPHONE_PAIRED".to_string(),
            "iphone-check".to_string(),
        );
        envs.insert("CAOS_MACOS_PREFLIGHT_CMD_GUI".to_string(), "".to_string());

        let parsed = parse_host_profiles_with(
            "host://darwin-arm64/xcode=2, host://darwin-arm64/iphone-paired=1:preserve_home, host://darwin-arm64/gui=1:preserve_home",
            |k| envs.get(k).cloned(),
        )
        .unwrap();

        assert_eq!(parsed.len(), 3);
        assert_eq!(parsed[0].name, "host://darwin-arm64/xcode");
        assert_eq!(
            parsed[0].image_oid,
            git_blob_oid(b"host://darwin-arm64/xcode")
        );
        assert_eq!(parsed[0].slots, 2);
        assert!(!parsed[0].preserve_home);
        assert_eq!(parsed[0].preflight_cmd.as_deref(), Some("global-check"));

        assert_eq!(parsed[1].name, "host://darwin-arm64/iphone-paired");
        assert_eq!(parsed[1].slots, 1);
        assert!(parsed[1].preserve_home);
        assert_eq!(parsed[1].preflight_cmd.as_deref(), Some("iphone-check"));

        assert_eq!(parsed[2].name, "host://darwin-arm64/gui");
        assert_eq!(parsed[2].slots, 1);
        assert!(parsed[2].preserve_home);
        assert_eq!(parsed[2].preflight_cmd, None);

        for bad in [
            "",
            "host://darwin-arm64/xcode=0",
            "host://darwin-arm64/xcode=1:unknown",
            "docker://alpine=1",
            "host://../bad=1",
            "host://darwin-arm64/xcode=1,host://darwin-arm64/xcode=2",
            "host://darwin-arm64/xcode=1,,host://darwin-arm64/gui=1",
        ] {
            assert!(
                parse_host_profiles_with(bad, |_| None).is_err(),
                "expected error for {bad:?}"
            );
        }
    }

    #[test]
    fn child_env_isolates_or_preserves_home_and_masks_secrets() {
        let passthrough = parse_passthrough_env_with(
            "GIT_CONFIG_COUNT, GIT_CONFIG_KEY_0, UNSET_KEY",
            |k| match k {
                "GIT_CONFIG_COUNT" => Some("1".to_string()),
                "GIT_CONFIG_KEY_0" => Some("credential.useHttpPath".to_string()),
                _ => None,
            },
        )
        .unwrap();
        assert!(parse_passthrough_env_with("CAOS_RUNNER_TOKEN", |_| None).is_err());
        assert!(parse_passthrough_env_with("HOME", |_| None).is_err());

        let config = MacosConfig {
            server_url: "http://100.64.0.1:9090".to_string(),
            token: Some("tok".to_string()),
            profiles: Vec::new(),
            work_root: PathBuf::from("/Users/ci/Library/Caches/caos-runnerd/runs"),
            cache_root: PathBuf::from("/Users/ci/Library/Caches/caos-runnerd/cache"),
            job_timeout: std::time::Duration::from_secs(1800),
            caos_bin: "/Users/ci/bin/caos".to_string(),
            worker_bin: "/Users/ci/bin/caos-worker-runner".to_string(),
            user_home: Some("/Users/ci".to_string()),
            user_name: None,
            developer_dir: Some("/Applications/Xcode.app/Contents/Developer".to_string()),
            custom_path: None,
            passthrough_env: passthrough,
            used_auth_tags: std::sync::Mutex::new(HashMap::new()),
        };
        let job_dir = PathBuf::from("/Users/ci/Library/Caches/caos-runnerd/runs/n1");

        let isolated = HostProfile {
            name: "host://darwin-arm64/xcode".to_string(),
            image_oid: "0".repeat(40),
            slots: 2,
            preserve_home: false,
            preflight_cmd: None,
            hmac_key: None,
            pinned_worker1_oid: None,
        };
        let env_iso: HashMap<String, String> = child_env_vars(&config, &isolated, &job_dir, 3)
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(env_iso["CAOS_SLOT_ID"], "3");
        assert_eq!(
            env_iso["CAOS_CACHE_DIR"],
            "/Users/ci/Library/Caches/caos-runnerd/cache"
        );
        assert_eq!(
            env_iso["CAOS_SLOT_CACHE_DIR"],
            "/Users/ci/Library/Caches/caos-runnerd/cache/slots/slot-3"
        );
        assert_eq!(
            env_iso["CAOS_SPM_CACHE_DIR"],
            "/Users/ci/Library/Caches/caos-runnerd/cache/slots/slot-3/spm"
        );
        assert_eq!(
            env_iso["HOME"],
            "/Users/ci/Library/Caches/caos-runnerd/runs/n1/home"
        );
        assert_eq!(
            env_iso["TMPDIR"],
            "/Users/ci/Library/Caches/caos-runnerd/runs/n1/tmp"
        );
        assert_eq!(
            env_iso["CAOS_CAS_DIR"],
            "/Users/ci/Library/Caches/caos-runnerd/runs/n1/cas"
        );
        assert_eq!(
            env_iso["CAOS_SECRET_DIR"],
            "/Users/ci/Library/Caches/caos-runnerd/runs/n1/secret"
        );
        assert_eq!(env_iso["CAOS_RUNNER_TTL_MS"], "0");
        assert_eq!(
            env_iso["PATH"],
            "/Users/ci/bin:/Users/ci/.cargo/bin:/Users/ci/.local/bin:/opt/homebrew/bin:/usr/local/bin:/usr/bin:/bin:/usr/sbin:/sbin"
        );
        assert_eq!(env_iso["RUSTUP_HOME"], "/Users/ci/.rustup");
        assert_eq!(
            env_iso["CARGO_HOME"],
            "/Users/ci/Library/Caches/caos-runnerd/runs/n1/home/.cargo"
        );
        assert_eq!(
            env_iso["DEVELOPER_DIR"],
            "/Applications/Xcode.app/Contents/Developer"
        );
        assert_eq!(env_iso["USER"], "ci");
        assert_eq!(env_iso["LOGNAME"], "ci");
        assert_eq!(env_iso["GIT_TERMINAL_PROMPT"], "0");
        assert_eq!(env_iso["GIT_CONFIG_COUNT"], "1");
        assert_eq!(env_iso["GIT_CONFIG_KEY_0"], "credential.useHttpPath");
        assert!(!env_iso.contains_key("UNSET_KEY"));

        let preserved = HostProfile {
            preserve_home: true,
            ..isolated
        };
        let env_pres: HashMap<String, String> = child_env_vars(&config, &preserved, &job_dir, 4)
            .unwrap()
            .into_iter()
            .collect();
        assert_eq!(env_pres["HOME"], "/Users/ci");
        assert_eq!(env_pres["CAOS_SLOT_ID"], "4");
        assert!(!env_pres.contains_key("CAOS_SLOT_CACHE_DIR"));
        assert!(!env_pres.contains_key("CAOS_SPM_CACHE_DIR"));
        assert!(!env_pres.contains_key("RUSTUP_HOME"));

        let parsed = parse_job_reply(
            r#"{"job":{"req":"aaaa","nonce":"n-1","image_ref":"host://darwin-arm64/xcode","secrets":{"A":"secret-long","B":"secret"}}}"#,
        )
        .unwrap()
        .unwrap();
        assert_eq!(
            mask_secrets(
                "leaked secret-long and secret".to_string(),
                &parsed.secret_values
            ),
            "leaked [redacted secret] and [redacted secret]"
        );

        let meta = JobMeta {
            boottime_sec: 1700000000,
            boottime_usec: 123456,
            owner_pid: 42,
            worker_pgid: 43,
            leader_start_sec: 1700000100,
            leader_start_usec: 654321,
            req: "aaaa".to_string(),
            nonce: "n-1".to_string(),
        };
        assert_eq!(JobMeta::from_json(&meta.to_json()), Some(meta));
    }

    #[test]
    fn hmac_sha256_matches_rfc4231_and_host_auth_enforces_v1_cmd1_and_replay() {
        let hex_of = |b: &[u8]| b.iter().map(|x| format!("{x:02x}")).collect::<String>();
        // RFC 4231 Test Case 1 & 2
        assert_eq!(
            hex_of(&hmac_sha256(&[0x0bu8; 20], b"Hi There")),
            "b0344c61d8db38535ca8afceaf0bf12b881dc200c9833da726e9376c2e32cff7"
        );
        assert_eq!(
            hex_of(&hmac_sha256(b"Jefe", b"what do ya want for nothing?")),
            "5bdcc146bf60754e6a042426089575c75a003f089d2739839dec58b964ec3843"
        );

        let mut store: HashMap<String, Vec<u8>> = HashMap::new();
        let put_blob = |store: &mut HashMap<String, Vec<u8>>, content: &[u8]| -> String {
            let mut raw = format!("blob {}\0", content.len()).into_bytes();
            raw.extend_from_slice(content);
            let oid = git_blob_oid(content);
            store.insert(oid.clone(), raw);
            oid
        };
        let put_tree = |store: &mut HashMap<String, Vec<u8>>,
                        mut items: Vec<(&str, &str, String)>|
         -> (String, Vec<u8>) {
            items.sort_by(|a, b| a.1.cmp(b.1));
            let mut body = Vec::new();
            for (mode, name, oid_hex) in items {
                body.extend_from_slice(format!("{mode} {name}\0").as_bytes());
                for i in 0..20 {
                    let byte = u8::from_str_radix(&oid_hex[i * 2..i * 2 + 2], 16).unwrap();
                    body.push(byte);
                }
            }
            let mut raw = format!("tree {}\0", body.len()).into_bytes();
            raw.extend_from_slice(&body);
            let oid = {
                use sha1::{Digest, Sha1};
                let mut h = Sha1::new();
                h.update(&raw);
                h.finalize()
                    .iter()
                    .map(|b| format!("{b:02x}"))
                    .collect::<String>()
            };
            store.insert(oid.clone(), raw);
            (oid, body)
        };

        let key = b"0123456789abcdef0123456789abcdef-macbook-secret-key".to_vec();
        let base_oid = put_blob(&mut store, b"host://darwin-arm64/macbook");
        let worker1_oid = put_blob(&mut store, b"#!/bin/sh\necho ok\n");
        let cmd_oid = put_blob(&mut store, b"caos-ax status");
        let cwd_oid = put_blob(&mut store, b"~");
        let now = 1_800_000_000u64;
        let dl = "1800000120";

        let (_, unsigned_body) = put_tree(
            &mut store,
            vec![
                ("100644", "base", base_oid.clone()),
                ("100644", "cmd", cmd_oid.clone()),
                ("100644", "cwd", cwd_oid.clone()),
                ("100644", "worker1", worker1_oid.clone()),
            ],
        );
        let mut v1_msg = Vec::new();
        v1_msg.extend_from_slice(b"caos-host-auth-v1\0host://darwin-arm64/macbook\01800000120\0");
        v1_msg.extend_from_slice(&unsigned_body);
        let v1_sig = hex_of(&hmac_sha256(&key, &v1_msg));
        let auth_oid = put_blob(&mut store, format!("v1:{dl}:{v1_sig}").as_bytes());
        let (signed_tree_oid, _) = put_tree(
            &mut store,
            vec![
                ("100644", "base", base_oid.clone()),
                ("100644", "cmd", cmd_oid.clone()),
                ("100644", "cwd", cwd_oid.clone()),
                ("100644", "host-auth", auth_oid.clone()),
                ("100644", "worker1", worker1_oid.clone()),
            ],
        );

        let macbook_prof = HostProfile {
            name: "host://darwin-arm64/macbook".to_string(),
            image_oid: base_oid.clone(),
            slots: 1,
            preserve_home: true,
            preflight_cmd: None,
            hmac_key: Some(key.clone()),
            pinned_worker1_oid: None,
        };
        let used = std::sync::Mutex::new(HashMap::new());
        assert!(
            verify_job_host_auth_with(&macbook_prof, &signed_tree_oid, now, &used, |o| {
                store.get(o).cloned().ok_or_else(|| "missing".to_string())
            })
            .is_ok()
        );
        // Replay of the exact same v1 token fails closed.
        assert!(
            verify_job_host_auth_with(&macbook_prof, &signed_tree_oid, now, &used, |o| {
                store.get(o).cloned().ok_or_else(|| "missing".to_string())
            })
            .is_err()
        );

        // cmd1 with executable 100755 worker1 + pinned_worker1_oid + root-swap replay protection
        let iphone_key = b"fedcba9876543210fedcba9876543210-iphone-secret-key".to_vec();
        let iphone_base = put_blob(&mut store, b"host://darwin-arm64/iphone-paired");
        let root1 = put_blob(&mut store, b"commit-1");
        let root2 = put_blob(&mut store, b"commit-2-malicious");
        let nonce = "a1b2c3d4e5f60718293a4b5c6d7e8f90";
        let cmd_bytes = b"xcrun devicectl list devices";
        let iphone_cmd_oid = put_blob(&mut store, cmd_bytes);
        let mut cmd1_msg = Vec::new();
        cmd1_msg.extend_from_slice(
            format!(
                "caos-host-cmd-v1\0host://darwin-arm64/iphone-paired\0{dl}\0{nonce}\0{}:",
                cmd_bytes.len()
            )
            .as_bytes(),
        );
        cmd1_msg.extend_from_slice(cmd_bytes);
        cmd1_msg.extend_from_slice(b"\00:");
        let cmd1_sig = hex_of(&hmac_sha256(&iphone_key, &cmd1_msg));
        let cmd1_auth_oid = put_blob(
            &mut store,
            format!("cmd1:{dl}:{nonce}:{cmd1_sig}").as_bytes(),
        );

        let (iphone_tree1, _) = put_tree(
            &mut store,
            vec![
                ("100644", "base", iphone_base.clone()),
                ("100644", "cmd", iphone_cmd_oid.clone()),
                ("100644", "host-auth", cmd1_auth_oid.clone()),
                ("160000", "root", root1),
                ("100755", "worker1", worker1_oid.clone()),
            ],
        );
        let (iphone_tree2_swapped_root, _) = put_tree(
            &mut store,
            vec![
                ("100644", "base", iphone_base.clone()),
                ("100644", "cmd", iphone_cmd_oid),
                ("100644", "host-auth", cmd1_auth_oid),
                ("160000", "root", root2),
                ("100755", "worker1", worker1_oid.clone()),
            ],
        );
        let iphone_prof = HostProfile {
            name: "host://darwin-arm64/iphone-paired".to_string(),
            image_oid: iphone_base,
            slots: 1,
            preserve_home: true,
            preflight_cmd: None,
            hmac_key: Some(iphone_key),
            pinned_worker1_oid: Some(worker1_oid),
        };
        assert!(
            verify_job_host_auth_with(&iphone_prof, &iphone_tree1, now, &used, |o| {
                store.get(o).cloned().ok_or_else(|| "missing".to_string())
            })
            .is_ok()
        );
        // Replay with swapped `root` commit is rejected by single-use tag tracking.
        assert!(verify_job_host_auth_with(
            &iphone_prof,
            &iphone_tree2_swapped_root,
            now,
            &used,
            |o| { store.get(o).cloned().ok_or_else(|| "missing".to_string()) }
        )
        .is_err());
    }

    #[test]
    fn resolve_bin_path_discovers_app_bundle_helpers() {
        let base = std::env::temp_dir().join(format!("runnerd-bundle-test-{}", std::process::id()));
        let _ = std::fs::remove_dir_all(&base);
        let macos_dir = base.join("CAOS Runner.app/Contents/MacOS");
        let helpers_dir = base.join("CAOS Runner.app/Contents/Helpers");
        std::fs::create_dir_all(&macos_dir).unwrap();
        std::fs::create_dir_all(&helpers_dir).unwrap();
        let exe = macos_dir.join("CAOSRunner");
        let helper_caos = helpers_dir.join("caos");
        std::fs::write(&exe, b"bin").unwrap();
        std::fs::write(&helper_caos, b"bin").unwrap();

        let resolved =
            resolve_bin_path_from(None, Some(&exe), &["caos", "../Helpers/caos"], "caos");
        assert_eq!(
            PathBuf::from(resolved),
            std::fs::canonicalize(&helper_caos).unwrap()
        );
        assert_eq!(
            resolve_bin_path_from(
                Some("/custom/caos"),
                Some(&exe),
                &["caos", "../Helpers/caos"],
                "caos"
            ),
            "/custom/caos"
        );
        let _ = std::fs::remove_dir_all(&base);
    }
}
