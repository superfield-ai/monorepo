// `GlobalConfig`'s methods, split out of `config.rs` (included there with
// `include!`) to keep that file under the repository's 2000-line ceiling.
// Same module, same visibility.

impl GlobalConfig {
    /// Parse the global file's text, validating it.
    pub fn parse(text: &str) -> Result<Self, String> {
        Self::parse_named(text, GLOBAL_CONFIG_DISPLAY)
    }

    fn parse_named(text: &str, file: &str) -> Result<Self, String> {
        let config: GlobalConfig = read(text, file, Which::Global)?;
        config.validate(file)?;
        Ok(config)
    }

    /// Render the global file. Nothing in forgectl writes it today — it is
    /// authored by hand — but the emitter is what the round-trip test uses to
    /// prove no key is silently dropped.
    pub fn render(&self) -> Result<String, String> {
        yaml::emit(self)
    }

    /// Read the global file. A missing file is `Ok(None)`; an operator who has
    /// never written one is the ordinary case.
    pub fn load(path: &Path) -> Result<Option<Self>, String> {
        let Some(text) = read_optional(path)? else {
            return Ok(None);
        };
        Self::parse_named(&text, &path.display().to_string()).map(Some)
    }

    fn validate(&self, file: &str) -> Result<(), String> {
        crate::config_keys::check_v1_downgrade(&self.flowd.v1_downgrade, file)?;
        no_empty_entries(&self.credentials.env, "credentials.env", file)?;
        for name in &self.credentials.env {
            validate_env_pointer(name, "credential pointer", file)?;
        }
        if !self.cluster.secret_env.is_empty() {
            validate_env_pointer(&self.cluster.secret_env, "'cluster.secret_env'", file)?;
        }
        if self.logs.retention_days > 0 && self.logs.grep_horizon_days > self.logs.retention_days {
            return Err(format!(
                "{} keeps CI logs for {} days but sets a grep horizon of {} days. A \
                 horizon outside the retention window describes nothing: no partition \
                 ever lives long enough to be compressed. Lower the horizon, or raise \
                 'logs.retention_days'.",
                file, self.logs.retention_days, self.logs.grep_horizon_days
            ));
        }
        // Equality is the same defect one day short of it, but only once
        // compression is actually asked for. Retention and compression are
        // tested with the same predicate, so a horizon *equal* to the retention
        // window means retention reaches every ordinary partition first and
        // 'logs.compress_beyond_horizon: true' is configuration that can never
        // fire. It is refused only when the flag is set, because the horizon
        // defaults to 30 and refusing it for a file that merely says
        // 'retention_days: 30' would reject a perfectly coherent config over a
        // key its author never wrote.
        if self.logs.compress_beyond_horizon
            && self.logs.retention_days > 0
            && self.logs.grep_horizon_days == self.logs.retention_days
        {
            return Err(format!(
                "{} asks for compression beyond a grep horizon of {} days but keeps CI \
                 logs for exactly {} days. Retention removes a partition on the same day \
                 compression would reach it, so nothing would ever be compressed. Lower \
                 'logs.grep_horizon_days', or raise 'logs.retention_days'.",
                file, self.logs.grep_horizon_days, self.logs.retention_days
            ));
        }
        Ok(())
    }
}
