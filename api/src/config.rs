use std::env;

#[derive(Debug, Clone)]
pub struct Config {
    pub database_url: String,
    pub jwt_secret: String,
    pub jwt_expiry_hours: i64,
    pub host: String,
    pub port: u16,
    pub ollama_url: String,
    pub ollama_embed_model: String,
    pub ollama_llm_model: String,
}

#[derive(Debug, thiserror::Error)]
pub enum ConfigError {
    #[error("Required environment variable {0} is not set")]
    MissingVar(String),

    #[error("Invalid value for environment variable {var}: {message}")]
    InvalidValue { var: String, message: String },
}

impl Config {
    /// A fully-populated config for tests, so the eight-field literal lives in
    /// one place and adding a field is a one-line change.
    ///
    /// `database_url` is deliberately empty: tests are handed a pool directly
    /// and nothing should dial this value.
    #[cfg(test)]
    pub fn for_tests(jwt_secret: &str, ollama_url: &str) -> Self {
        Self {
            database_url: String::new(),
            jwt_secret: jwt_secret.to_string(),
            jwt_expiry_hours: 1,
            host: "127.0.0.1".to_string(),
            port: 0,
            ollama_url: ollama_url.to_string(),
            ollama_embed_model: "test-embed".to_string(),
            ollama_llm_model: "test-llm".to_string(),
        }
    }

    pub fn from_env() -> Result<Self, ConfigError> {
        Self::from_getter(|k| env::var(k).ok())
    }

    fn from_getter<F>(get: F) -> Result<Self, ConfigError>
    where
        F: Fn(&str) -> Option<String>,
    {
        let database_url =
            get("DATABASE_URL").ok_or_else(|| ConfigError::MissingVar("DATABASE_URL".into()))?;
        let jwt_secret =
            get("JWT_SECRET").ok_or_else(|| ConfigError::MissingVar("JWT_SECRET".into()))?;
        let jwt_expiry_hours = get("JWT_EXPIRY_HOURS")
            .unwrap_or_else(|| "24".to_string())
            .parse::<i64>()
            .map_err(|e| ConfigError::InvalidValue {
                var: "JWT_EXPIRY_HOURS".into(),
                message: e.to_string(),
            })?;
        let host = get("HOST").unwrap_or_else(|| "0.0.0.0".to_string());
        let port = get("PORT")
            .unwrap_or_else(|| "3000".to_string())
            .parse::<u16>()
            .map_err(|e| ConfigError::InvalidValue {
                var: "PORT".into(),
                message: e.to_string(),
            })?;
        let ollama_url = get("OLLAMA_URL").unwrap_or_else(|| "http://localhost:11434".to_string());
        let ollama_embed_model =
            get("OLLAMA_EMBED_MODEL").unwrap_or_else(|| "nomic-embed-text".to_string());
        let ollama_llm_model = get("OLLAMA_LLM_MODEL").unwrap_or_else(|| "llama3.2:3b".to_string());

        Ok(Self {
            database_url,
            jwt_secret,
            jwt_expiry_hours,
            host,
            port,
            ollama_url,
            ollama_embed_model,
            ollama_llm_model,
        })
    }

    pub fn listen_addr(&self) -> String {
        format!("{}:{}", self.host, self.port)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::HashMap;

    fn getter(vars: HashMap<&'static str, &'static str>) -> impl Fn(&str) -> Option<String> {
        move |k: &str| vars.get(k).map(|s| (*s).to_string())
    }

    fn minimal_required() -> HashMap<&'static str, &'static str> {
        HashMap::from([
            ("DATABASE_URL", "postgres://localhost/test"),
            ("JWT_SECRET", "secret"),
        ])
    }

    #[test]
    fn from_getter_succeeds_with_only_required_vars() {
        let cfg = Config::from_getter(getter(minimal_required())).unwrap();
        assert_eq!(cfg.database_url, "postgres://localhost/test");
        assert_eq!(cfg.jwt_secret, "secret");
        assert_eq!(cfg.jwt_expiry_hours, 24);
        assert_eq!(cfg.host, "0.0.0.0");
        assert_eq!(cfg.port, 3000);
        assert_eq!(cfg.ollama_url, "http://localhost:11434");
        assert_eq!(cfg.ollama_embed_model, "nomic-embed-text");
        assert_eq!(cfg.ollama_llm_model, "llama3.2:3b");
    }

    #[test]
    fn from_getter_overrides_optional_vars() {
        let vars = HashMap::from([
            ("DATABASE_URL", "postgres://db/x"),
            ("JWT_SECRET", "s"),
            ("JWT_EXPIRY_HOURS", "48"),
            ("HOST", "127.0.0.1"),
            ("PORT", "8080"),
            ("OLLAMA_URL", "http://ollama:11434"),
            ("OLLAMA_EMBED_MODEL", "custom-embed"),
            ("OLLAMA_LLM_MODEL", "custom-llm"),
        ]);
        let cfg = Config::from_getter(getter(vars)).unwrap();
        assert_eq!(cfg.jwt_expiry_hours, 48);
        assert_eq!(cfg.host, "127.0.0.1");
        assert_eq!(cfg.port, 8080);
        assert_eq!(cfg.ollama_url, "http://ollama:11434");
        assert_eq!(cfg.ollama_embed_model, "custom-embed");
        assert_eq!(cfg.ollama_llm_model, "custom-llm");
    }

    #[test]
    fn missing_database_url_returns_error() {
        let mut vars = minimal_required();
        vars.remove("DATABASE_URL");
        let err = Config::from_getter(getter(vars)).unwrap_err();
        match err {
            ConfigError::MissingVar(v) => assert_eq!(v, "DATABASE_URL"),
            other => panic!("expected MissingVar(DATABASE_URL), got {other:?}"),
        }
    }

    #[test]
    fn missing_jwt_secret_returns_error() {
        let mut vars = minimal_required();
        vars.remove("JWT_SECRET");
        let err = Config::from_getter(getter(vars)).unwrap_err();
        match err {
            ConfigError::MissingVar(v) => assert_eq!(v, "JWT_SECRET"),
            other => panic!("expected MissingVar(JWT_SECRET), got {other:?}"),
        }
    }

    #[test]
    fn invalid_port_returns_error() {
        let mut vars = minimal_required();
        vars.insert("PORT", "not-a-number");
        let err = Config::from_getter(getter(vars)).unwrap_err();
        match err {
            ConfigError::InvalidValue { var, .. } => assert_eq!(var, "PORT"),
            other => panic!("expected InvalidValue for PORT, got {other:?}"),
        }
    }

    #[test]
    fn invalid_jwt_expiry_hours_returns_error() {
        let mut vars = minimal_required();
        vars.insert("JWT_EXPIRY_HOURS", "abc");
        let err = Config::from_getter(getter(vars)).unwrap_err();
        match err {
            ConfigError::InvalidValue { var, .. } => assert_eq!(var, "JWT_EXPIRY_HOURS"),
            other => panic!("expected InvalidValue for JWT_EXPIRY_HOURS, got {other:?}"),
        }
    }

    #[test]
    fn missing_var_display_includes_var_name() {
        let err = ConfigError::MissingVar("DATABASE_URL".into());
        assert!(err.to_string().contains("DATABASE_URL"));
    }

    #[test]
    fn invalid_value_display_includes_var_and_message() {
        let err = ConfigError::InvalidValue {
            var: "PORT".into(),
            message: "expected integer".into(),
        };
        let s = err.to_string();
        assert!(s.contains("PORT"));
        assert!(s.contains("expected integer"));
    }

    #[test]
    fn listen_addr_combines_host_and_port() {
        let cfg = Config::from_getter(getter(minimal_required())).unwrap();
        assert_eq!(cfg.listen_addr(), "0.0.0.0:3000");
    }
}
