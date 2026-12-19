//! PostgreSQL engine, ported from searx/engines/postgresql.py.
//!
//! An offline engine: it runs the configured SELECT statement against a
//! PostgreSQL database and returns the rows as key/value results.

use std::collections::BTreeMap;
use std::sync::Arc;
use std::time::Duration;

use tokio::sync::Semaphore;

use crate::engine::util::ResultBuilder;
use crate::engine::{
    Engine, EngineDefaults, EngineError, EngineItem, EngineMeta, EngineRequest, EngineResponse,
};
use crate::query::Query;
use crate::results::Template;
use crate::settings::EngineConfig;

// engine-id: postgresql

const DEFAULTS: EngineDefaults = EngineDefaults {
    categories: &["general"],
    shortcut: "",
    paging: true,
    time_range_support: false,
    safesearch: false,
    language_support: false,
    weight: 1.0,
    timeout: 5.0,
};

/// A PostgreSQL connection description.
pub struct Postgresql {
    meta: EngineMeta,
    permits: Semaphore,
    host: String,
    port: u16,
    database: String,
    username: String,
    password: String,
    query_str: String,
    limit: i64,
}

impl Postgresql {
    pub fn from_config(config: &EngineConfig) -> Result<Arc<Self>, String> {
        let meta = EngineMeta::from_config(config, DEFAULTS);
        let query_str = meta.opt_str("query_str").unwrap_or("").trim().to_string();
        if query_str.is_empty() {
            return Err("postgresql requires the query_str option".into());
        }
        if !query_str.to_lowercase().starts_with("select ") {
            return Err("postgresql only supports SELECT statements".into());
        }
        let host = meta.opt_str("host").unwrap_or("127.0.0.1").to_string();
        let port = meta
            .opt_i64("port")
            .and_then(|value| u16::try_from(value).ok())
            .unwrap_or(5432);
        let database = meta.opt_str("database").unwrap_or("").to_string();
        let username = meta.opt_str("username").unwrap_or("").to_string();
        let password = meta.opt_str("password").unwrap_or("").to_string();
        let limit = meta.opt_i64("limit").unwrap_or(10).max(1);
        Ok(Arc::new(Self {
            meta,
            permits: Semaphore::new(4),
            host,
            port,
            database,
            username,
            password,
            query_str,
            limit,
        }))
    }

    fn timeout(&self) -> Duration {
        self.meta.timeout.max(Duration::from_millis(100))
    }

    fn config(&self) -> tokio_postgres::Config {
        let timeout = self.timeout();
        let milliseconds = timeout.as_millis().max(1).min(u128::from(i32::MAX as u32));
        let keepalive =
            Duration::from_secs(timeout.as_secs() + u64::from(timeout.subsec_nanos() > 0));
        let options = format!("-c statement_timeout={milliseconds} -c lock_timeout={milliseconds}");
        let mut config = tokio_postgres::Config::new();
        config
            .host(&self.host)
            .port(self.port)
            .dbname(&self.database)
            .user(&self.username)
            .password(self.password.clone())
            .connect_timeout(timeout)
            .tcp_user_timeout(timeout)
            // Whole seconds only: a sub-second value makes setsockopt fail with EINVAL.
            .keepalives_idle(keepalive)
            .keepalives_interval(keepalive)
            .keepalives_retries(1)
            .options(&options);
        config
    }
}

impl Engine for Postgresql {
    fn meta(&self) -> &EngineMeta {
        &self.meta
    }

    fn build_request(&self, _query: &Query, _pageno: u32) -> Result<EngineRequest, EngineError> {
        Err(EngineError::Message(
            "postgresql is an offline engine".into(),
        ))
    }

    fn parse(
        &self,
        _response: &EngineResponse,
        _query: &Query,
    ) -> Result<Vec<EngineItem>, EngineError> {
        Ok(Vec::new())
    }

    fn is_offline(&self) -> bool {
        true
    }

    fn search_offline(&self, query: &Query, pageno: u32) -> Result<Vec<EngineItem>, EngineError> {
        let offset = i64::from(pageno.saturating_sub(1)) * self.limit;
        let statement = format!("{} LIMIT {} OFFSET {}", self.query_str, self.limit, offset);
        // Fail fast rather than queueing another blocking thread behind a stuck database.
        let _permit = self
            .permits
            .try_acquire()
            .map_err(|_| EngineError::Message("postgresql: too many concurrent queries".into()))?;
        let config = self.config();
        let text = query.query_text();
        let timeout = self.timeout();
        // A private runtime on its own thread: this method may run inside a
        // Tokio worker, where blocking on a nested runtime is not allowed.
        let rows = std::thread::scope(|scope| {
            std::thread::Builder::new()
                .name("postgresql-query".into())
                .spawn_scoped(scope, || run_query(&config, &statement, &text, timeout))
                .map_err(|error| {
                    EngineError::Message(format!("postgresql: cannot start query worker: {error}"))
                })?
                .join()
                .map_err(|_| EngineError::Message("postgresql: query worker panicked".into()))?
        })?;
        Ok(rows
            .into_iter()
            .enumerate()
            .map(|(index, row)| row_to_item(index, row))
            .collect())
    }
}

/// Runs one statement under a hard deadline covering connect and read.
///
/// Dropping the runtime on expiry closes the socket, so a peer that accepts
/// the connection and then stays silent cannot strand the worker.
fn run_query(
    config: &tokio_postgres::Config,
    statement: &str,
    text: &str,
    timeout: Duration,
) -> Result<Vec<BTreeMap<String, String>>, EngineError> {
    let runtime = tokio::runtime::Builder::new_current_thread()
        .enable_all()
        .build()
        .map_err(|error| EngineError::Message(format!("postgresql: runtime: {error}")))?;
    runtime.block_on(async {
        tokio::time::timeout(timeout, async {
            let (client, connection) =
                config
                    .connect(tokio_postgres::NoTls)
                    .await
                    .map_err(|error| {
                        EngineError::Message(format!("postgresql: cannot connect: {error}"))
                    })?;
            tokio::spawn(connection);
            let rows = client.query(statement, &[&text]).await.map_err(|error| {
                EngineError::Message(format!("postgresql: query failed: {error}"))
            })?;
            Ok(rows
                .iter()
                .map(|row| {
                    row.columns()
                        .iter()
                        .enumerate()
                        .map(|(column_index, column)| {
                            let value = row
                                .try_get::<usize, Option<String>>(column_index)
                                .unwrap_or(None)
                                .unwrap_or_default();
                            (column.name().to_string(), value)
                        })
                        .collect()
                })
                .collect())
        })
        .await
        .map_err(|_| EngineError::Message("postgresql: query timed out".into()))?
    })
}

/// One row as a key/value result (upstream KeyValue result type).
pub(crate) fn row_to_item(index: usize, row: BTreeMap<String, String>) -> EngineItem {
    let title = ["title", "name", "label", "valkey_key"]
        .iter()
        .find_map(|key| row.get(*key).filter(|value| !value.is_empty()).cloned())
        .or_else(|| row.values().find(|value| !value.is_empty()).cloned())
        .unwrap_or_else(|| format!("row {}", index + 1));
    let mut builder =
        ResultBuilder::new(format!("keyvalue:{index}"), title).template(Template::KeyValue);
    for (key, value) in &row {
        builder = builder.metadata(key, value);
    }
    builder.build()
}

#[cfg(test)]
mod tests {
    use super::*;

    fn config() -> EngineConfig {
        let mut config = EngineConfig::new("postgresql", "postgresql", "", &["general"]);
        config.extra.insert(
            "query_str".into(),
            toml::Value::String("SELECT * FROM docs WHERE body = $1".to_string()),
        );
        config
            .extra
            .insert("database".into(), toml::Value::String("searx".into()));
        config
    }

    #[test]
    fn requires_a_select_statement() {
        let bare = EngineConfig::new("postgresql", "postgresql", "", &["general"]);
        assert!(Postgresql::from_config(&bare).is_err());
        let mut update = bare;
        update.extra.insert(
            "query_str".into(),
            toml::Value::String("UPDATE docs SET body = 1".into()),
        );
        assert!(Postgresql::from_config(&update).is_err());
    }

    #[test]
    fn reads_the_connection_settings() {
        let engine = Postgresql::from_config(&config()).expect("engine");
        assert_eq!(engine.host, "127.0.0.1");
        assert_eq!(engine.port, 5432);
        assert_eq!(engine.limit, 10);
        assert_eq!(engine.config().get_dbname(), Some("searx"));
        assert_eq!(engine.permits.available_permits(), 4);
        assert!(engine.is_offline());
    }

    fn settings_for(port: u16, timeout: f64) -> EngineConfig {
        let mut settings = config();
        settings.timeout = Some(timeout);
        settings
            .extra
            .insert("port".into(), toml::Value::Integer(i64::from(port)));
        settings
    }

    #[test]
    fn sub_second_timeouts_keep_whole_second_keepalives() {
        let engine = Postgresql::from_config(&settings_for(1, 0.2)).expect("engine");
        let config = engine.config();
        assert_eq!(config.get_keepalives_idle(), Duration::from_secs(1));
        assert_eq!(
            config.get_keepalives_interval(),
            Some(Duration::from_secs(1))
        );
        // The socket options are applied on connect: refusal must not be EINVAL.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let engine =
            Postgresql::from_config(&settings_for(listener.local_addr().unwrap().port(), 0.2))
                .expect("engine");
        let closer = std::thread::spawn(move || drop(listener.accept()));
        let error = runtime
            .block_on(engine.config().connect(tokio_postgres::NoTls))
            .err()
            .expect("a closed peer never completes the handshake");
        closer.join().unwrap();
        assert!(
            !format!("{error:?}").contains("Invalid argument"),
            "{error:?}"
        );
    }

    #[test]
    fn silent_peers_time_out_and_release_every_permit() {
        let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
        let engine =
            Postgresql::from_config(&settings_for(listener.local_addr().unwrap().port(), 0.3))
                .expect("engine");
        let held = Arc::new(std::sync::Mutex::new(Vec::new()));
        let keeper = held.clone();
        // Detached on purpose: it blocks in accept once the test is done.
        std::thread::spawn(move || {
            while let Ok((stream, _)) = listener.accept() {
                keeper.lock().unwrap().push(stream);
            }
        });
        let query = Query::parse("rust", &crate::engine::EngineRegistry::default(), &[]);
        // More attempts than permits: a leaked permit would turn the last into
        // "too many concurrent queries".
        for _ in 0..6 {
            let started = std::time::Instant::now();
            let error = match engine.search_offline(&query, 1) {
                Err(EngineError::Message(message)) => message,
                other => panic!("expected an error, got {other:?}"),
            };
            assert_eq!(error, "postgresql: query timed out");
            assert!(started.elapsed() < Duration::from_secs(2));
            assert_eq!(engine.permits.available_permits(), 4);
        }
    }

    #[test]
    fn rows_become_keyvalue_results() {
        let mut row = BTreeMap::new();
        row.insert("title".to_string(), "Doc".to_string());
        row.insert("url".to_string(), "https://example.test".to_string());
        let item = row_to_item(0, row);
        match item {
            EngineItem::Result(result) => {
                assert_eq!(result.title, "Doc");
                assert_eq!(result.template, Template::KeyValue);
                assert_eq!(
                    result.metadata.get("url").map(String::as_str),
                    Some("https://example.test")
                );
            }
            _ => panic!("expected a result"),
        }
    }
}
