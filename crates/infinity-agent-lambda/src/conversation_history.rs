use async_trait::async_trait;
use aws_config::BehaviorVersion;
use aws_sdk_dsql::{
    Client as DsqlClient,
    auth_token::{AuthTokenGenerator, Config},
};
use aws_types::region::Region;
use infinity_agent_core::ThreadId;
use infinity_agent_core::message::InfinityMessage;
use infinity_agent_core::stores::CompactionSummary;
use infinity_agent_core::traits::{ConversationStore, SpawnContext, SpawnKind, ThreadSpawn};
use infinity_provider_protocol::message::Message;
use lambda_runtime::Error;
use sqlx::{Pool, Postgres, Row, postgres::PgConnectOptions};

#[derive(Clone)]
pub struct DsqlConversationStore {
    pool: Pool<Postgres>,
}

#[derive(Debug)]
pub struct DsqlError(String);
impl std::fmt::Display for DsqlError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.0)
    }
}
impl std::error::Error for DsqlError {}

impl From<String> for DsqlError {
    fn from(s: String) -> Self {
        DsqlError(s)
    }
}

impl DsqlConversationStore {
    pub async fn new(_dsql_client: &DsqlClient, cluster_endpoint: &str) -> Result<Self, Error> {
        let region = std::env::var("AWS_REGION")
            .or_else(|_| std::env::var("AWS_DEFAULT_REGION"))
            .unwrap_or_else(|_| "us-east-1".to_owned());

        tracing::info!(
            "Generating DSQL auth token for cluster: {} in region: {}",
            cluster_endpoint,
            region
        );

        let sdk_config = aws_config::load_defaults(BehaviorVersion::latest()).await;
        let dsql_config = Config::builder()
            .hostname(cluster_endpoint)
            .region(Region::new(region))
            .build()
            .map_err(|e| Error::from(format!("Failed to build DSQL auth config: {}", e)))?;

        let signer = AuthTokenGenerator::new(dsql_config);
        let password_token = signer
            .db_connect_admin_auth_token(&sdk_config)
            .await
            .map_err(|e| Error::from(format!("Failed to generate DSQL auth token: {}", e)))?;

        let connection_options = PgConnectOptions::new()
            .host(cluster_endpoint)
            .port(5432)
            .database("postgres")
            .username("admin")
            .password(password_token.as_str())
            .ssl_mode(sqlx::postgres::PgSslMode::Require);

        tracing::info!("Connecting to DSQL cluster at: {}", cluster_endpoint);

        let pool = sqlx::postgres::PgPoolOptions::new()
            .max_connections(5)
            .connect_with(connection_options)
            .await
            .map_err(|e| {
                tracing::error!("DSQL connection failed: {}", e);
                Error::from(format!(
                    "Failed to connect to DSQL cluster '{}': {}.",
                    cluster_endpoint, e
                ))
            })?;

        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS conversation_history (
                session_id VARCHAR(255) NOT NULL,
                message_order BIGINT NOT NULL,
                -- The dedup id an input from the input queue arrived under;
                -- NULL for content the runtime created itself (model output,
                -- synthetic tool results), which is never redelivered.
                message_id VARCHAR(255),
                message_data TEXT NOT NULL,
                created_at TIMESTAMP WITH TIME ZONE DEFAULT NOW(),
                PRIMARY KEY (session_id, message_order)
            )"#,
        )
        .execute(&pool)
        .await
        .map_err(|e| Error::from(format!("Failed to create table: {}", e)))?;

        sqlx::query(
            r#"CREATE INDEX ASYNC IF NOT EXISTS idx_conversation_history_session_order
            ON conversation_history (session_id, message_order)"#,
        )
        .execute(&pool)
        .await
        .map_err(|e| Error::from(format!("Failed to create index: {}", e)))?;

        // Migration: tables created before entries without a dedup id
        // existed declared `message_id NOT NULL`. Only issue
        // the DDL when that constraint is actually present, so a fresh
        // cluster never runs it.
        let message_id_not_null: bool = sqlx::query_scalar(
            r#"SELECT EXISTS (
                SELECT 1 FROM information_schema.columns
                WHERE table_name = 'conversation_history'
                  AND column_name = 'message_id'
                  AND is_nullable = 'NO'
            )"#,
        )
        .fetch_one(&pool)
        .await
        .map_err(|e| Error::from(format!("Failed to inspect message_id column: {}", e)))?;
        if message_id_not_null {
            sqlx::query(
                r#"ALTER TABLE conversation_history ALTER COLUMN message_id DROP NOT NULL"#,
            )
            .execute(&pool)
            .await
            .map_err(|e| Error::from(format!("Failed to make message_id nullable: {}", e)))?;
        }

        sqlx::query(
            r#"CREATE INDEX ASYNC IF NOT EXISTS idx_conversation_history_session_message_id
            ON conversation_history (session_id, message_id)"#,
        )
        .execute(&pool)
        .await
        .map_err(|e| Error::from(format!("Failed to create message_id index: {}", e)))?;

        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS thread_hierarchy (
                thread_id VARCHAR(255) PRIMARY KEY,
                parent_thread_id VARCHAR(255),
                root_thread_id VARCHAR(255) NOT NULL,
                spawn_message_order BIGINT,
                spawn_tool_call_id VARCHAR(255),
                closed BOOLEAN NOT NULL DEFAULT FALSE,
                is_subscription_event BOOLEAN NOT NULL DEFAULT FALSE,
                created_at TIMESTAMP WITH TIME ZONE DEFAULT NOW()
            )"#,
        )
        .execute(&pool)
        .await
        .map_err(|e| Error::from(format!("Failed to create thread_hierarchy table: {}", e)))?;

        sqlx::query(
            r#"ALTER TABLE thread_hierarchy ADD COLUMN IF NOT EXISTS is_compaction BOOLEAN NOT NULL DEFAULT FALSE"#,
        )
        .execute(&pool)
        .await
        .map_err(|e| Error::from(format!("Failed to add is_compaction column: {}", e)))?;

        sqlx::query(
            r#"ALTER TABLE thread_hierarchy ADD COLUMN IF NOT EXISTS fresh_context BOOLEAN NOT NULL DEFAULT FALSE"#,
        )
        .execute(&pool)
        .await
        .map_err(|e| Error::from(format!("Failed to add fresh_context column: {}", e)))?;

        // The spawn's identity (see `ThreadSpawn::spawn_key`): a repeated
        // spawn under the same parent resolves to the existing row.
        sqlx::query(
            r#"ALTER TABLE thread_hierarchy ADD COLUMN IF NOT EXISTS spawn_key VARCHAR(255)"#,
        )
        .execute(&pool)
        .await
        .map_err(|e| Error::from(format!("Failed to add spawn_key column: {}", e)))?;

        sqlx::query(
            r#"CREATE TABLE IF NOT EXISTS compaction_summaries (
                thread_id VARCHAR(255) NOT NULL,
                up_to_order BIGINT NOT NULL,
                summary TEXT NOT NULL,
                created_at TIMESTAMP WITH TIME ZONE DEFAULT NOW(),
                PRIMARY KEY (thread_id, up_to_order)
            )"#,
        )
        .execute(&pool)
        .await
        .map_err(|e| {
            Error::from(format!(
                "Failed to create compaction_summaries table: {}",
                e
            ))
        })?;

        // Migration: the system prompt snapshot recorded with a compaction.
        sqlx::query(
            r#"ALTER TABLE compaction_summaries ADD COLUMN IF NOT EXISTS system_prompt TEXT"#,
        )
        .execute(&pool)
        .await
        .map_err(|e| Error::from(format!("Failed to add system_prompt column: {}", e)))?;

        Ok(Self { pool })
    }
}

/// Decode a `message_data` column: the current [`InfinityMessage`] JSON, or
/// the legacy bare [`Message`] written before display metadata was stored.
/// Undecodable rows are logged and skipped.
fn parse_message_data(json_str: String) -> Option<InfinityMessage> {
    if let Ok(msg) = serde_json::from_str::<InfinityMessage>(&json_str) {
        Some(msg)
    } else if let Ok(msg) = serde_json::from_str::<Message>(&json_str) {
        Some(InfinityMessage::from_message(msg))
    } else {
        tracing::error!("skipping undecodable conversation_history row: {json_str}");
        None
    }
}

#[async_trait]
impl ConversationStore for DsqlConversationStore {
    type Error = DsqlError;

    async fn ensure_root_thread(&self, thread_id: &ThreadId<str>) -> Result<(), DsqlError> {
        sqlx::query(
            r#"INSERT INTO thread_hierarchy (thread_id, parent_thread_id, root_thread_id)
            VALUES ($1, NULL, $1)
            ON CONFLICT (thread_id) DO NOTHING"#,
        )
        .bind(thread_id.as_str())
        .execute(&self.pool)
        .await
        .map_err(|e| DsqlError(format!("Failed to ensure root thread: {}", e)))?;
        Ok(())
    }

    async fn thread_exists(&self, thread_id: &ThreadId<str>) -> Result<bool, DsqlError> {
        sqlx::query_scalar::<_, bool>(
            "SELECT EXISTS (SELECT 1 FROM thread_hierarchy WHERE thread_id = $1)",
        )
        .bind(thread_id.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DsqlError(format!("Failed to check thread existence: {e}")))
    }

    async fn load_history_up_to(
        &self,
        session_id: &ThreadId<str>,
        start_from: Option<i64>,
        up_to: Option<i64>,
    ) -> Result<Vec<InfinityMessage>, DsqlError> {
        let mut query =
            String::from("SELECT message_data FROM conversation_history WHERE session_id = $1");
        let mut bind_idx = 2;

        if start_from.is_some() {
            query.push_str(&format!(" AND message_order > ${}", bind_idx));
            bind_idx += 1;
        }
        if up_to.is_some() {
            query.push_str(&format!(" AND message_order <= ${}", bind_idx));
        }
        query.push_str(" ORDER BY message_order ASC");

        let mut q = sqlx::query(&query).bind(session_id.as_str());
        if let Some(n) = start_from {
            q = q.bind(n);
        }
        if let Some(n) = up_to {
            q = q.bind(n);
        }

        let rows = q
            .fetch_all(&self.pool)
            .await
            .map_err(|e| DsqlError(format!("Failed to load history: {}", e)))?;

        Ok(rows
            .iter()
            .filter_map(|row| parse_message_data(row.get("message_data")))
            .collect())
    }

    async fn append_messages(
        &self,
        session_id: &ThreadId<str>,
        messages: Vec<(InfinityMessage, Option<String>)>,
    ) -> Result<(), DsqlError> {
        if messages.is_empty() {
            return Ok(());
        }

        let max_order: Option<i64> = sqlx::query_scalar(
            r#"SELECT COALESCE(MAX(message_order), 0)
            FROM conversation_history WHERE session_id = $1"#,
        )
        .bind(session_id.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DsqlError(format!("Failed to get max order: {}", e)))?;

        let mut current_order = max_order.unwrap_or(0);
        let mut session_ids = Vec::new();
        let mut message_orders = Vec::new();
        let mut message_ids_vec: Vec<Option<String>> = Vec::new();
        let mut message_data = Vec::new();

        for (message, message_id) in messages {
            current_order += 1;
            let json_str = serde_json::to_string(&message)
                .map_err(|e| DsqlError(format!("Failed to serialize message: {}", e)))?;
            session_ids.push(session_id.as_str().to_owned());
            message_orders.push(current_order);
            message_ids_vec.push(message_id);
            message_data.push(json_str);
        }

        let mut tx = self
            .pool
            .begin()
            .await
            .map_err(|e| DsqlError(format!("Failed to begin transaction: {}", e)))?;

        sqlx::query(
            r#"INSERT INTO conversation_history (session_id, message_order, message_id, message_data)
            SELECT * FROM UNNEST($1::text[], $2::bigint[], $3::text[], $4::text[])
            ON CONFLICT (session_id, message_order) DO NOTHING"#,
        )
        .bind(&session_ids)
        .bind(&message_orders)
        .bind(&message_ids_vec)
        .bind(&message_data)
        .execute(&mut *tx)
        .await
        .map_err(|e| DsqlError(format!("Failed to batch insert messages: {}", e)))?;

        tx.commit()
            .await
            .map_err(|e| DsqlError(format!("Failed to commit transaction: {}", e)))?;
        Ok(())
    }

    async fn is_message_processed(
        &self,
        thread_id: &ThreadId<str>,
        message_id: &str,
    ) -> Result<bool, DsqlError> {
        // Inputs are stored with their dedup id, so this is a point lookup
        // on the history itself.
        sqlx::query_scalar(
            r#"SELECT EXISTS (
                SELECT 1 FROM conversation_history WHERE session_id = $1 AND message_id = $2
            )"#,
        )
        .bind(thread_id.as_str())
        .bind(message_id)
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DsqlError(format!("Failed to check processed message id: {e}")))
    }

    async fn spawn_thread(&self, spawn: ThreadSpawn) -> Result<ThreadId, DsqlError> {
        // Idempotency: a spawn that already happened resolves to its child.
        let existing: Option<String> = sqlx::query_scalar(
            r#"SELECT thread_id FROM thread_hierarchy WHERE parent_thread_id = $1 AND spawn_key = $2"#,
        )
        .bind(spawn.parent_thread_id.as_str())
        .bind(&spawn.spawn_key)
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DsqlError(format!("Failed to look up existing spawn: {}", e)))?;
        if let Some(existing) = existing {
            return Ok(ThreadId::from(existing));
        }

        let new_thread_id = ThreadId::from(uuid::Uuid::new_v4().to_string());

        let (spawn_message_order, fresh_context) = match spawn.context {
            SpawnContext::InheritUpTo(order) => (order as i64, false),
            SpawnContext::Fresh => (0, true),
        };

        let root_thread_id: String = sqlx::query_scalar(
            r#"SELECT root_thread_id FROM thread_hierarchy WHERE thread_id = $1"#,
        )
        .bind(spawn.parent_thread_id.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DsqlError(format!("Failed to find parent thread: {}", e)))?;

        // Content before link: the seed rows first (keyed by an id nothing
        // references yet), then the hierarchy row, which is what makes the
        // child exist. A crash in between leaves unreferenced history rows
        // that are never loaded, never a reachable child without its seed.
        let seed = (spawn.seed)(&new_thread_id);
        self.append_messages(&new_thread_id, seed).await?;

        sqlx::query(
            r#"INSERT INTO thread_hierarchy (thread_id, parent_thread_id, root_thread_id, spawn_message_order, spawn_tool_call_id, is_subscription_event, fresh_context, is_compaction, spawn_key)
            VALUES ($1, $2, $3, $4, $5, $6, $7, $8, $9)"#,
        )
        .bind(new_thread_id.as_str())
        .bind(spawn.parent_thread_id.as_str())
        .bind(&root_thread_id)
        .bind(spawn_message_order)
        .bind(spawn.spawn_tool_call_id.as_str())
        .bind(spawn.kind == SpawnKind::SubscriptionEvent)
        .bind(fresh_context)
        .bind(spawn.kind == SpawnKind::Compaction)
        .bind(&spawn.spawn_key)
        .execute(&self.pool)
        .await
        .map_err(|e| DsqlError(format!("Failed to spawn thread: {}", e)))?;

        Ok(new_thread_id)
    }

    async fn is_thread_closed(&self, thread_id: &ThreadId<str>) -> Result<bool, DsqlError> {
        let row: Option<(bool,)> =
            sqlx::query_as(r#"SELECT closed FROM thread_hierarchy WHERE thread_id = $1"#)
                .bind(thread_id.as_str())
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| DsqlError(format!("Failed to check thread closed: {}", e)))?;
        Ok(row.map(|(c,)| c).unwrap_or(false))
    }

    async fn close_thread(&self, thread_id: &ThreadId<str>) -> Result<(), DsqlError> {
        sqlx::query(r#"UPDATE thread_hierarchy SET closed = TRUE WHERE thread_id = $1"#)
            .bind(thread_id.as_str())
            .execute(&self.pool)
            .await
            .map_err(|e| DsqlError(format!("Failed to close thread: {}", e)))?;
        Ok(())
    }

    async fn is_subscription_event_thread(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<bool, DsqlError> {
        let row: Option<(bool,)> = sqlx::query_as(
            r#"SELECT is_subscription_event FROM thread_hierarchy WHERE thread_id = $1"#,
        )
        .bind(thread_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DsqlError(format!("Failed to check subscription event: {}", e)))?;
        Ok(row.map(|(v,)| v).unwrap_or(false))
    }

    async fn is_fresh_context_thread(&self, thread_id: &ThreadId<str>) -> Result<bool, DsqlError> {
        let row: Option<(bool,)> =
            sqlx::query_as(r#"SELECT fresh_context FROM thread_hierarchy WHERE thread_id = $1"#)
                .bind(thread_id.as_str())
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| DsqlError(format!("Failed to check fresh context thread: {}", e)))?;
        Ok(row.map(|(v,)| v).unwrap_or(false))
    }

    async fn get_thread_parent_info(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Option<(ThreadId, rap_protocol::ToolCallId)>, DsqlError> {
        let row = sqlx::query(
            r#"SELECT parent_thread_id, spawn_tool_call_id FROM thread_hierarchy WHERE thread_id = $1"#,
        )
        .bind(thread_id.as_str())
        .fetch_one(&self.pool)
        .await
        .map_err(|e| DsqlError(format!("Failed to get thread info: {}", e)))?;

        let parent: Option<String> = row.get("parent_thread_id");
        let tool_call_id: Option<String> = row.get("spawn_tool_call_id");
        match (parent, tool_call_id) {
            (Some(p), Some(t)) => Ok(Some((ThreadId::from(p), rap_protocol::ToolCallId::from(t)))),
            _ => Ok(None),
        }
    }

    async fn get_open_child_threads(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<ThreadId>, DsqlError> {
        let rows: Vec<(String,)> = sqlx::query_as(
            r#"SELECT thread_id FROM thread_hierarchy WHERE parent_thread_id = $1 AND closed = FALSE"#,
        )
        .bind(thread_id.as_str())
        .fetch_all(&self.pool)
        .await
        .map_err(|e| DsqlError(format!("Failed to list open child threads: {}", e)))?;
        Ok(rows.into_iter().map(|(id,)| ThreadId::from(id)).collect())
    }

    async fn get_ancestor_chain(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Vec<(ThreadId, i64)>, DsqlError> {
        let mut result: Vec<(ThreadId, i64)> = Vec::new();
        let mut current = thread_id.as_str().to_owned();

        loop {
            let row = sqlx::query(
                r#"SELECT parent_thread_id, spawn_message_order FROM thread_hierarchy WHERE thread_id = $1"#,
            )
            .bind(&current)
            .fetch_one(&self.pool)
            .await
            .map_err(|e| DsqlError(format!("Failed to get thread info: {}", e)))?;

            let parent: Option<String> = row.get("parent_thread_id");
            let spawn_order: Option<i64> = row.get("spawn_message_order");

            match parent {
                Some(p) => {
                    result.push((ThreadId::from(p.clone()), spawn_order.unwrap_or(0)));
                    current = p;
                }
                None => break,
            }
        }

        result.reverse();
        Ok(result)
    }

    async fn save_compaction_summary(
        &self,
        thread_id: &ThreadId<str>,
        summary: &str,
        up_to_order: i64,
        system_prompt: Option<&str>,
    ) -> Result<(), DsqlError> {
        // One row carries the summary and its prompt snapshot.
        sqlx::query(
            r#"INSERT INTO compaction_summaries (thread_id, up_to_order, summary, system_prompt)
            VALUES ($1, $2, $3, $4)
            ON CONFLICT (thread_id, up_to_order) DO UPDATE SET summary = $3, system_prompt = $4"#,
        )
        .bind(thread_id.as_str())
        .bind(up_to_order)
        .bind(summary)
        .bind(system_prompt)
        .execute(&self.pool)
        .await
        .map_err(|e| DsqlError(format!("Failed to save compaction summary: {}", e)))?;
        Ok(())
    }

    async fn load_latest_compaction_summary_up_to(
        &self,
        thread_id: &ThreadId<str>,
        up_to_order: Option<i64>,
    ) -> Result<Option<CompactionSummary>, DsqlError> {
        let row = match up_to_order {
            Some(n) => {
                sqlx::query(
                    r#"SELECT summary, up_to_order, system_prompt FROM compaction_summaries
                    WHERE thread_id = $1 AND up_to_order <= $2
                    ORDER BY up_to_order DESC LIMIT 1"#,
                )
                .bind(thread_id.as_str())
                .bind(n)
                .fetch_optional(&self.pool)
                .await
            }
            None => {
                sqlx::query(
                    r#"SELECT summary, up_to_order, system_prompt FROM compaction_summaries
                    WHERE thread_id = $1 ORDER BY up_to_order DESC LIMIT 1"#,
                )
                .bind(thread_id.as_str())
                .fetch_optional(&self.pool)
                .await
            }
        }
        .map_err(|e| DsqlError(format!("Failed to load compaction summary: {}", e)))?;

        Ok(row.map(|r| CompactionSummary {
            summary: r.get("summary"),
            up_to_order: r.get("up_to_order"),
            system_prompt: r.get("system_prompt"),
        }))
    }

    async fn is_compaction_thread(&self, thread_id: &ThreadId<str>) -> Result<bool, DsqlError> {
        let row: Option<(bool,)> =
            sqlx::query_as(r#"SELECT is_compaction FROM thread_hierarchy WHERE thread_id = $1"#)
                .bind(thread_id.as_str())
                .fetch_optional(&self.pool)
                .await
                .map_err(|e| DsqlError(format!("Failed to check compaction thread: {}", e)))?;
        Ok(row.map(|(v,)| v).unwrap_or(false))
    }

    async fn get_thread_spawn_order(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<Option<i64>, DsqlError> {
        let row: Option<(Option<i64>,)> = sqlx::query_as(
            r#"SELECT spawn_message_order FROM thread_hierarchy WHERE thread_id = $1"#,
        )
        .bind(thread_id.as_str())
        .fetch_optional(&self.pool)
        .await
        .map_err(|e| DsqlError(format!("Failed to get spawn order: {}", e)))?;
        Ok(row.and_then(|(v,)| v))
    }
}
