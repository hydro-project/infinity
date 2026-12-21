//! Registry of model providers and the models they offer.
//!
//! Providers are stored in a map keyed by their stable unique id (e.g.
//! `"bedrock"`). Models are identified globally by a [`ModelRef`]
//! (provider id + provider-scoped model id).
//!
//! Providers run as separate processes configured in
//! `~/.infinity/providers.json` (see [`ProvidersConfig`]): each entry maps a
//! provider id to the command that serves that provider over a Unix socket.
//! The daemon spawns each command, reads the socket path the process prints
//! on stdout, and talks to it through a
//! [`RemoteModelProvider`](infinity_provider_protocol::remote::RemoteModelProvider).

use infinity_agent_core::ThreadId;
use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use infinity_protocol::{ModelRef, ProviderFailure};
use infinity_provider_protocol::remote::RemoteModelProvider;
use infinity_provider_protocol::{ModelEntry, ModelProvider};
use serde::{Deserialize, Serialize};
use tokio::io::AsyncBufReadExt;

type BoxError = Box<dyn std::error::Error + Send + Sync>;

/// How long to wait for a spawned provider process to print its socket path.
const PROVIDER_STARTUP_TIMEOUT: Duration = Duration::from_secs(30);

/// Configuration for a single model provider process in `providers.json`.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct ProviderConfig {
    /// Command (argv) that serves this provider over a Unix socket and
    /// prints the socket path on stdout.
    pub command: Vec<String>,
    /// Installation source info (mirroring rap.json toolset commands) so the
    /// provider can be re-installed by `infinity provider update`.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub crate_name: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub git: Option<String>,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub path: Option<String>,
}

/// The providers configured in `~/.infinity/providers.json`: a JSON object
/// mapping provider id to a [`ProviderConfig`], e.g.:
///
/// ```json
/// {
///   "bedrock": { "command": ["infinity-provider-bedrock"] },
///   "custom": { "command": ["my-provider", "--flag"], "crate_name": "my-provider" }
/// }
/// ```
///
/// Stored as a `Vec` of `(id, config)` pairs because the JSON object's
/// insertion order is significant — providers are registered in config
/// order, and the first model of the first provider is the global default
/// unless a favorite model is set (see [`ModelCatalog::default_ref`]).
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ProvidersConfig {
    pub providers: Vec<(String, ProviderConfig)>,
}

impl ProvidersConfig {
    pub fn get(&self, id: &str) -> Option<&ProviderConfig> {
        self.providers
            .iter()
            .find(|(pid, _)| pid == id)
            .map(|(_, config)| config)
    }

    /// Insert or replace the config for `id`, preserving its position when
    /// it already exists.
    pub fn upsert(&mut self, id: String, config: ProviderConfig) {
        if let Some((_, existing)) = self.providers.iter_mut().find(|(pid, _)| *pid == id) {
            *existing = config;
        } else {
            self.providers.push((id, config));
        }
    }
}

// Serialize as a JSON object (entries in `providers` order).
impl Serialize for ProvidersConfig {
    fn serialize<S: serde::Serializer>(&self, serializer: S) -> Result<S::Ok, S::Error> {
        use serde::ser::SerializeMap;
        let mut map = serializer.serialize_map(Some(self.providers.len()))?;
        for (id, config) in &self.providers {
            map.serialize_entry(id, config)?;
        }
        map.end()
    }
}

// Deserialize from a JSON object, preserving the document's entry order
// (serde visits map entries in the order they appear in the input).
impl<'de> Deserialize<'de> for ProvidersConfig {
    fn deserialize<D: serde::Deserializer<'de>>(deserializer: D) -> Result<Self, D::Error> {
        struct OrderedMapVisitor;

        impl<'de> serde::de::Visitor<'de> for OrderedMapVisitor {
            type Value = ProvidersConfig;

            fn expecting(&self, f: &mut std::fmt::Formatter) -> std::fmt::Result {
                f.write_str("a map from provider id to provider config")
            }

            fn visit_map<A: serde::de::MapAccess<'de>>(
                self,
                mut access: A,
            ) -> Result<Self::Value, A::Error> {
                let mut providers = Vec::new();
                while let Some((id, config)) = access.next_entry::<String, ProviderConfig>()? {
                    providers.push((id, config));
                }
                Ok(ProvidersConfig { providers })
            }
        }

        deserializer.deserialize_map(OrderedMapVisitor)
    }
}

/// Load the providers config from `path`. There is no implicit default: at
/// least one provider must be configured (e.g. via
/// `infinity provider install`) for the daemon to start.
pub fn load_providers_config(path: &Path) -> Result<ProvidersConfig, BoxError> {
    if !path.exists() {
        return Err(format!(
            "no model providers configured ({} not found); \
             run `infinity provider install <id> --crate <name>` to install one \
             (e.g. `infinity provider install bedrock --crate infinity-provider-bedrock`)",
            path.display()
        )
        .into());
    }
    let json = std::fs::read_to_string(path)
        .map_err(|e| format!("failed to read {}: {e}", path.display()))?;
    let config: ProvidersConfig = serde_json::from_str(&json)
        .map_err(|e| format!("failed to parse {}: {e}", path.display()))?;
    if config.providers.is_empty() {
        return Err(format!("no providers configured in {}", path.display()).into());
    }
    let mut seen = std::collections::HashSet::new();
    for (provider_id, provider) in &config.providers {
        if provider_id.is_empty() {
            return Err(format!("empty provider id in {}", path.display()).into());
        }
        if !seen.insert(provider_id) {
            return Err(
                format!("duplicate provider id {provider_id} in {}", path.display()).into(),
            );
        }
        if provider.command.is_empty() {
            return Err(format!(
                "provider {provider_id} in {} has an empty command",
                path.display()
            )
            .into());
        }
    }
    Ok(config)
}

/// Forward a child output stream to the daemon's tracing log, line by line.
/// Also keeps the pipe drained so the child never blocks on a full pipe.
fn forward_output_to_log(
    provider_id: &str,
    stream_name: &'static str,
    stream: impl tokio::io::AsyncRead + Unpin + Send + 'static,
) {
    let id = provider_id.to_owned();
    tokio::spawn(async move {
        let mut lines = tokio::io::BufReader::new(stream).lines();
        loop {
            match lines.next_line().await {
                Ok(Some(line)) => tracing::info!("provider {id} {stream_name}: {line}"),
                Ok(None) => break,
                Err(e) => {
                    tracing::warn!("failed reading {stream_name} of provider {id}: {e}");
                    break;
                }
            }
        }
    });
}

/// Spawn a provider process and wait for it to print its socket path on
/// stdout. The returned [`Child`](tokio::process::Child) kills the process
/// when dropped; callers must keep it alive for as long as the provider is
/// in use.
///
/// The child gets a null stdin and piped stdout/stderr — never the daemon's
/// own handles, which can be closed pipes when the daemon was auto-launched
/// in the background. Everything the provider prints (beyond the initial
/// socket path line) is forwarded to the daemon's log.
pub async fn spawn_provider(
    provider_id: &str,
    command: &[String],
) -> Result<(RemoteModelProvider, tokio::process::Child), BoxError> {
    let mut child = tokio::process::Command::new(&command[0])
        .args(&command[1..])
        .stdin(std::process::Stdio::null())
        .stdout(std::process::Stdio::piped())
        .stderr(std::process::Stdio::piped())
        .kill_on_drop(true)
        .spawn()
        .map_err(|e| {
            format!(
                "failed to spawn provider {provider_id} ({}): {e}",
                command[0]
            )
        })?;

    // Forward stderr to the log right away so startup logs are captured and
    // a chatty provider can't fill the pipe while we wait for the socket
    // path below.
    let stderr = child
        .stderr
        .take()
        .expect("bug: piped child stderr missing");
    forward_output_to_log(provider_id, "stderr", stderr);

    let stdout = child
        .stdout
        .take()
        .expect("bug: piped child stdout missing");
    let mut lines = tokio::io::BufReader::new(stdout).lines();
    let socket_path = tokio::time::timeout(PROVIDER_STARTUP_TIMEOUT, lines.next_line())
        .await
        .map_err(|_| format!("provider {provider_id} did not print a socket path in time"))?
        .map_err(|e| format!("failed reading socket path from provider {provider_id}: {e}"))?
        .ok_or_else(|| format!("provider {provider_id} exited without printing a socket path"))?;

    // Forward any further stdout output to the log as well.
    forward_output_to_log(provider_id, "stdout", lines.into_inner());

    Ok((RemoteModelProvider::new(socket_path.trim()), child))
}

/// Providers spawned from the config by [`spawn_configured_providers`].
pub struct SpawnedProviders {
    /// `(provider_id, provider)` pairs for [`ModelCatalog::new`], in config
    /// order.
    pub providers: Vec<(String, Arc<dyn ModelProvider>)>,
    /// Child process handles, which must be kept alive for as long as the
    /// providers are in use.
    pub processes: Vec<tokio::process::Child>,
    /// Providers that failed to start. These are skipped (the daemon runs
    /// with the remaining providers) and reported to clients.
    pub failures: Vec<ProviderFailure>,
}

/// Spawn every provider in the config. A provider that fails to start is
/// logged and recorded in [`SpawnedProviders::failures`] rather than
/// failing the whole daemon; [`ModelCatalog::new`] errors only if no
/// provider ends up offering any model.
pub async fn spawn_configured_providers(config: &ProvidersConfig) -> SpawnedProviders {
    let mut spawned = SpawnedProviders {
        providers: Vec::new(),
        processes: Vec::new(),
        failures: Vec::new(),
    };
    for (provider_id, provider_config) in &config.providers {
        match spawn_provider(provider_id, &provider_config.command).await {
            Ok((provider, child)) => {
                tracing::info!(
                    "provider {provider_id} serving on {}",
                    provider.socket_path().display()
                );
                spawned
                    .providers
                    .push((provider_id.clone(), Arc::new(provider) as _));
                spawned.processes.push(child);
            }
            Err(e) => {
                tracing::error!("provider {provider_id} failed to start: {e}");
                spawned.failures.push(ProviderFailure {
                    provider_id: provider_id.clone(),
                    error: e.to_string(),
                });
            }
        }
    }
    spawned
}

/// A model in the catalog, tagged with the provider that offers it.
#[derive(Clone)]
pub struct CatalogModel {
    pub provider_id: String,
    pub entry: ModelEntry,
}

/// All registered providers and their available models.
pub struct ModelCatalog {
    /// Providers keyed by their stable unique id.
    providers: HashMap<String, Arc<dyn ModelProvider>>,
    /// Flattened list of all available models, in registration order.
    models: Vec<CatalogModel>,
    /// The fallback default model (the first model of the first provider),
    /// used when no favorite is available.
    fallback_default: ModelRef,
    /// Configured providers that are unavailable (failed to start or to
    /// list their models), in registration order.
    failed_providers: Vec<ProviderFailure>,
    /// The user's ordered favorite models (see [`Self::set_favorites`]).
    favorites: Mutex<Favorites>,
}

/// The ordered favorite models and where they are persisted.
#[derive(Default)]
struct Favorites {
    models: Vec<ModelRef>,
    /// File the favorites are persisted to; `None` keeps them in memory only.
    path: Option<PathBuf>,
}

/// On-disk format of the favorites file (`favorite_models.json`).
#[derive(Serialize, Deserialize)]
struct FavoritesFile {
    /// Format version (see [`crate::persist::FAVORITE_MODELS_VERSION`]).
    version: u32,
    favorite_models: Vec<ModelRef>,
}

impl ModelCatalog {
    /// Build a catalog from `(provider_id, provider)` pairs (in registration
    /// order). Provider ids must be stable, unique, and non-empty. The first
    /// model of the first provider is the global default until a favorite
    /// is set (see [`Self::default_ref`]).
    ///
    /// `failed_providers` lists providers that already failed before reaching
    /// the catalog (e.g. their process failed to spawn). A provider whose
    /// `list_models` call fails is added to that list and skipped. Building
    /// the catalog fails only if no models are available at all.
    pub async fn new(
        providers: Vec<(String, Arc<dyn ModelProvider>)>,
        mut failed_providers: Vec<ProviderFailure>,
    ) -> Result<Self, BoxError> {
        let mut provider_map: HashMap<String, Arc<dyn ModelProvider>> = HashMap::new();
        let mut models = Vec::new();

        for (provider_id, provider) in providers {
            // The empty string is reserved: the conversation store uses an
            // empty provider id as the serde sentinel for thread metadata
            // that predates per-thread model tracking.
            if provider_id.is_empty() {
                return Err("model provider id must not be empty".into());
            }
            if provider_map.contains_key(&provider_id) {
                return Err(format!("duplicate model provider id: {provider_id}").into());
            }
            if failed_providers
                .iter()
                .any(|f| f.provider_id == provider_id)
            {
                return Err(format!("duplicate model provider id: {provider_id}").into());
            }
            match provider.list_models().await {
                Ok(entries) => {
                    for entry in entries {
                        models.push(CatalogModel {
                            provider_id: provider_id.clone(),
                            entry,
                        });
                    }
                    provider_map.insert(provider_id, provider);
                }
                Err(e) => {
                    tracing::error!("failed to list models from provider {provider_id}: {e}");
                    failed_providers.push(ProviderFailure {
                        provider_id,
                        error: format!("failed to list models: {e}"),
                    });
                }
            }
        }

        let Some(first) = models.first() else {
            let mut msg = "no models available from any provider".to_owned();
            for f in &failed_providers {
                msg.push_str(&format!("\n  provider {}: {}", f.provider_id, f.error));
            }
            return Err(msg.into());
        };
        let fallback_default = ModelRef {
            provider_id: first.provider_id.clone(),
            model_id: first.entry.model_id.clone(),
        };

        Ok(Self {
            providers: provider_map,
            models,
            fallback_default,
            failed_providers,
            favorites: Mutex::new(Favorites::default()),
        })
    }

    /// Load the favorite models persisted at `path` (if it exists) and
    /// persist future changes there.
    ///
    /// A missing file means no favorites. An unreadable or corrupt file is
    /// an error rather than being silently replaced, so the user's list is
    /// not lost.
    pub fn load_favorites(&self, path: PathBuf) -> Result<(), BoxError> {
        let models = match crate::persist::read_versioned_json(
            &path,
            crate::persist::FAVORITE_MODELS_VERSION,
        )? {
            Some((_version, value)) => {
                serde_json::from_value::<FavoritesFile>(value)
                    .map_err(|e| format!("failed to parse {}: {e}", path.display()))?
                    .favorite_models
            }
            None => Vec::new(),
        };
        *self
            .favorites
            .lock()
            .expect("bug: favorites mutex poisoned") = Favorites {
            models,
            path: Some(path),
        };
        Ok(())
    }

    /// The user's favorite models, in order. May include models that are
    /// not currently in the catalog (e.g. from a provider that failed to
    /// start, or from a remote daemon).
    pub fn favorites(&self) -> Vec<ModelRef> {
        self.favorites
            .lock()
            .expect("bug: favorites mutex poisoned")
            .models
            .clone()
    }

    /// Replace the favorite models (duplicates are dropped, keeping the
    /// first occurrence) and persist them. Returns the stored list.
    pub fn set_favorites(&self, models: Vec<ModelRef>) -> Result<Vec<ModelRef>, BoxError> {
        let mut deduped: Vec<ModelRef> = Vec::with_capacity(models.len());
        for model in models {
            if !deduped.contains(&model) {
                deduped.push(model);
            }
        }
        let mut favorites = self
            .favorites
            .lock()
            .expect("bug: favorites mutex poisoned");
        if let Some(path) = &favorites.path {
            crate::persist::write_json_atomic(
                path,
                &FavoritesFile {
                    version: crate::persist::FAVORITE_MODELS_VERSION,
                    favorite_models: deduped.clone(),
                },
            )?;
        }
        favorites.models = deduped.clone();
        Ok(deduped)
    }

    /// The first favorite available in `models`, if any — the default model
    /// for new sessions on a daemon offering `models` (e.g. a remote).
    pub fn first_favorite_in(&self, models: &[infinity_protocol::ModelInfo]) -> Option<ModelRef> {
        self.favorites
            .lock()
            .expect("bug: favorites mutex poisoned")
            .models
            .iter()
            .find(|f| models.iter().any(|m| m.is(f)))
            .cloned()
    }

    /// Configured providers that are unavailable (failed to start or to
    /// list their models).
    pub fn failed_providers(&self) -> &[ProviderFailure] {
        &self.failed_providers
    }

    /// All available models, in registration order.
    pub fn models(&self) -> &[CatalogModel] {
        &self.models
    }

    /// The global default model: the first favorite that is available, or
    /// else the first model of the first provider.
    pub fn default_ref(&self) -> ModelRef {
        self.favorites
            .lock()
            .expect("bug: favorites mutex poisoned")
            .models
            .iter()
            .find(|f| self.find(f).is_some())
            .cloned()
            .unwrap_or_else(|| self.fallback_default.clone())
    }

    /// The entry for the global default model.
    pub fn default_entry(&self) -> &ModelEntry {
        self.find(&self.default_ref())
            .expect("bug: default model missing from catalog")
    }

    /// All available models as protocol [`ModelInfo`](infinity_protocol::ModelInfo)s,
    /// in registration order.
    pub fn model_infos(&self) -> Vec<infinity_protocol::ModelInfo> {
        self.models
            .iter()
            .map(|m| infinity_protocol::ModelInfo {
                display_name: m.entry.display_name.clone(),
                provider_id: m.provider_id.clone(),
                model_id: m.entry.model_id.clone(),
                context_window: m.entry.context_window,
            })
            .collect()
    }

    /// Look up a model's entry by reference.
    pub fn find(&self, model: &ModelRef) -> Option<&ModelEntry> {
        self.models
            .iter()
            .find(|m| m.provider_id == model.provider_id && m.entry.model_id == model.model_id)
            .map(|m| &m.entry)
    }

    /// Look up a provider by its id.
    pub fn provider(&self, provider_id: &str) -> Option<&Arc<dyn ModelProvider>> {
        self.providers.get(provider_id)
    }

    /// Resolve a selected model to a concrete `(ModelRef, entry)`, falling
    /// back to the global default when the selection is no longer available.
    /// Returns `(model, entry, fell_back)` where `fell_back` is true when a
    /// stale selection was replaced by the default.
    pub fn resolve(&self, selected: &ModelRef) -> (ModelRef, &ModelEntry, bool) {
        if let Some(entry) = self.find(selected) {
            return (selected.clone(), entry, false);
        }
        let default = self.default_ref();
        let entry = self
            .find(&default)
            .expect("bug: default model missing from catalog");
        (default, entry, true)
    }
}

/// [`ModelSource`] over the daemon's catalog: each completion round resolves
/// the model persisted for its thread in the conversation store, falling back
/// to the global default when the selection is no longer available. Model
/// switching is just persisting a new selection — the next round picks it up,
/// and an in-flight completion finishes on the model it started with.
pub struct CatalogModelSource {
    pub catalog: Arc<ModelCatalog>,
    pub conversation_store: crate::memory_store::PersistentConversationStore,
}

#[async_trait::async_trait(?Send)]
impl infinity_agent_core::system::ModelSource for CatalogModelSource {
    async fn resolve(
        &self,
        thread_id: &ThreadId<str>,
    ) -> Result<infinity_agent_core::system::ResolvedModel, BoxError> {
        let selected = self.conversation_store.get_thread_model(thread_id);
        let (model_ref, entry, fell_back) = self.catalog.resolve(&selected);
        if fell_back {
            tracing::warn!(
                "model {}/{} is not available for thread {}; using default {}/{}",
                selected.provider_id,
                selected.model_id,
                thread_id,
                model_ref.provider_id,
                model_ref.model_id
            );
        }
        let provider = self
            .catalog
            .provider(&model_ref.provider_id)
            .expect("bug: cataloged model's provider missing from catalog")
            .clone();
        Ok(infinity_agent_core::system::ResolvedModel {
            provider,
            model_id: model_ref.model_id,
            context_window: entry.context_window,
            supports_image_input: entry.supports_image_input,
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use infinity_provider_protocol::{CompletionError, CompletionRequest, ModelStream};

    /// A provider whose `list_models` returns a fixed result.
    struct StaticProvider(Result<Vec<ModelEntry>, String>);

    #[async_trait::async_trait]
    impl ModelProvider for StaticProvider {
        async fn list_models(&self) -> Result<Vec<ModelEntry>, BoxError> {
            self.0.clone().map_err(Into::into)
        }

        async fn invoke_model(
            &self,
            _model_id: &str,
            _request: CompletionRequest,
        ) -> Result<ModelStream, CompletionError> {
            Err(CompletionError::ResponseError(
                "not used in catalog tests".to_owned(),
            ))
        }
    }

    fn entry(id: &str) -> ModelEntry {
        ModelEntry {
            model_id: id.to_owned(),
            display_name: id.to_owned(),
            context_window: 0,
            max_output_tokens: None,
            supports_image_input: false,
        }
    }

    #[tokio::test]
    async fn catalog_skips_providers_that_fail_to_list_models() {
        let catalog = ModelCatalog::new(
            vec![
                (
                    "broken".to_owned(),
                    Arc::new(StaticProvider(Err("boom".to_owned()))) as _,
                ),
                (
                    "working".to_owned(),
                    Arc::new(StaticProvider(Ok(vec![entry("m1")]))) as _,
                ),
            ],
            vec![ProviderFailure {
                provider_id: "unspawned".to_owned(),
                error: "failed to spawn".to_owned(),
            }],
        )
        .await
        .expect("catalog with one working provider");

        assert_eq!(catalog.default_ref().provider_id, "working");
        assert_eq!(catalog.models().len(), 1);
        assert!(catalog.provider("broken").is_none());
        let failed: Vec<&str> = catalog
            .failed_providers()
            .iter()
            .map(|f| f.provider_id.as_str())
            .collect();
        assert_eq!(failed, ["unspawned", "broken"]);
        assert!(catalog.failed_providers()[1].error.contains("boom"));
    }

    fn model_ref(provider_id: &str, model_id: &str) -> ModelRef {
        ModelRef {
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
        }
    }

    async fn two_provider_catalog() -> ModelCatalog {
        ModelCatalog::new(
            vec![
                (
                    "p1".to_owned(),
                    Arc::new(StaticProvider(Ok(vec![entry("a"), entry("b")]))) as _,
                ),
                (
                    "p2".to_owned(),
                    Arc::new(StaticProvider(Ok(vec![entry("c")]))) as _,
                ),
            ],
            Vec::new(),
        )
        .await
        .expect("build catalog")
    }

    #[tokio::test]
    async fn default_is_first_available_favorite() {
        let catalog = two_provider_catalog().await;
        assert_eq!(catalog.default_ref(), model_ref("p1", "a"));

        // Unavailable favorites are skipped; duplicates are dropped.
        let stored = catalog
            .set_favorites(vec![
                model_ref("gone", "x"),
                model_ref("p2", "c"),
                model_ref("p1", "b"),
                model_ref("p2", "c"),
            ])
            .expect("set favorites");
        assert_eq!(
            stored,
            [
                model_ref("gone", "x"),
                model_ref("p2", "c"),
                model_ref("p1", "b")
            ]
        );
        assert_eq!(catalog.default_ref(), model_ref("p2", "c"));
        assert_eq!(catalog.default_entry().model_id, "c");

        // A stale selection falls back to the favorites-based default.
        let (resolved, _, fell_back) = catalog.resolve(&model_ref("gone", "y"));
        assert!(fell_back);
        assert_eq!(resolved, model_ref("p2", "c"));

        // Clearing the favorites restores the first model of the first provider.
        catalog.set_favorites(Vec::new()).expect("clear favorites");
        assert_eq!(catalog.default_ref(), model_ref("p1", "a"));
    }

    #[tokio::test]
    async fn first_favorite_in_matches_other_model_lists() {
        let catalog = two_provider_catalog().await;
        catalog
            .set_favorites(vec![model_ref("p1", "b"), model_ref("remote", "r")])
            .expect("set favorites");
        let info = |provider_id: &str, model_id: &str| infinity_protocol::ModelInfo {
            display_name: model_id.to_owned(),
            provider_id: provider_id.to_owned(),
            model_id: model_id.to_owned(),
            context_window: 0,
        };
        assert_eq!(
            catalog.first_favorite_in(&[info("remote", "q"), info("remote", "r")]),
            Some(model_ref("remote", "r"))
        );
        assert_eq!(catalog.first_favorite_in(&[info("remote", "q")]), None);
    }

    #[tokio::test]
    async fn favorites_persist_across_catalogs() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("favorite_models.json");

        let catalog = two_provider_catalog().await;
        catalog
            .load_favorites(path.clone())
            .expect("missing favorites file loads as empty");
        assert!(catalog.favorites().is_empty());
        catalog
            .set_favorites(vec![model_ref("p2", "c"), model_ref("p1", "a")])
            .expect("set favorites");

        let reloaded = two_provider_catalog().await;
        reloaded.load_favorites(path).expect("load favorites");
        assert_eq!(
            reloaded.favorites(),
            [model_ref("p2", "c"), model_ref("p1", "a")]
        );
        assert_eq!(reloaded.default_ref(), model_ref("p2", "c"));
    }

    #[tokio::test]
    async fn unreadable_favorites_file_is_not_overwritten() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("favorite_models.json");
        let catalog = two_provider_catalog().await;

        std::fs::write(&path, "not json").expect("write favorites");
        assert!(catalog.load_favorites(path.clone()).is_err());

        // A failed load leaves favorites in memory only, so the user's file
        // is kept for inspection rather than silently replaced.
        catalog
            .set_favorites(vec![model_ref("p1", "b")])
            .expect("set favorites");
        assert_eq!(catalog.default_ref(), model_ref("p1", "b"));
        assert_eq!(
            std::fs::read_to_string(&path).expect("read favorites"),
            "not json"
        );
    }

    #[tokio::test]
    async fn catalog_errors_when_no_provider_works() {
        let Err(err) = ModelCatalog::new(
            vec![(
                "broken".to_owned(),
                Arc::new(StaticProvider(Err("boom".to_owned()))) as _,
            )],
            vec![ProviderFailure {
                provider_id: "unspawned".to_owned(),
                error: "failed to spawn".to_owned(),
            }],
        )
        .await
        else {
            panic!("catalog without models should be an error");
        };
        let err = err.to_string();
        assert!(err.contains("boom"), "error should list failures: {err}");
        assert!(
            err.contains("failed to spawn"),
            "error should list failures: {err}"
        );
    }

    #[tokio::test]
    async fn spawn_records_failed_providers_without_erroring() {
        let mut config = ProvidersConfig::default();
        config.upsert(
            "missing".to_owned(),
            ProviderConfig {
                command: vec!["/nonexistent/infinity-test-provider".to_owned()],
                crate_name: None,
                git: None,
                path: None,
            },
        );
        let spawned = spawn_configured_providers(&config).await;
        assert!(spawned.providers.is_empty());
        assert!(spawned.processes.is_empty());
        assert_eq!(spawned.failures.len(), 1);
        assert_eq!(spawned.failures[0].provider_id, "missing");
    }

    #[test]
    fn missing_providers_config_is_an_error() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let Err(err) = load_providers_config(&dir.path().join("providers.json")) else {
            panic!("missing config should be an error");
        };
        assert!(
            err.to_string().contains("infinity provider install"),
            "error should point at `infinity provider install`: {err}"
        );
    }

    #[test]
    fn providers_config_parses_entries_and_preserves_order() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("providers.json");
        // Note: ids deliberately not in alphabetical order — the document
        // order must be preserved (it determines the default provider).
        std::fs::write(
            &path,
            r#"{
                "zeta": { "command": ["zeta-provider"] },
                "bedrock": {
                    "command": ["infinity-provider-bedrock"],
                    "crate_name": "infinity-provider-bedrock"
                },
                "custom": {
                    "command": ["/usr/local/bin/my-provider", "--flag", "value"],
                    "crate_name": "my-provider",
                    "git": "https://example.com/my-provider.git"
                }
            }"#,
        )
        .expect("write config");
        let config = load_providers_config(&path).expect("load config");
        let ids: Vec<&str> = config.providers.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["zeta", "bedrock", "custom"]);
        let custom = config.get("custom").expect("custom provider");
        assert_eq!(
            custom.command,
            vec![
                "/usr/local/bin/my-provider".to_owned(),
                "--flag".to_owned(),
                "value".to_owned()
            ]
        );
        assert_eq!(custom.crate_name.as_deref(), Some("my-provider"));
        assert_eq!(
            custom.git.as_deref(),
            Some("https://example.com/my-provider.git")
        );
        assert_eq!(custom.path, None);
    }

    #[test]
    fn providers_config_round_trips_in_order() {
        let mut config = ProvidersConfig::default();
        config.upsert(
            "zeta".to_owned(),
            ProviderConfig {
                command: vec!["zeta-provider".to_owned()],
                crate_name: None,
                git: None,
                path: None,
            },
        );
        config.upsert(
            "alpha".to_owned(),
            ProviderConfig {
                command: vec!["alpha-provider".to_owned()],
                crate_name: Some("alpha-provider".to_owned()),
                git: None,
                path: Some("/src/alpha".to_owned()),
            },
        );
        let json = serde_json::to_string_pretty(&config).expect("serialize");
        // "zeta" must come before "alpha" in the serialized object.
        assert!(json.find("zeta").expect("zeta") < json.find("alpha").expect("alpha"));
        let parsed: ProvidersConfig = serde_json::from_str(&json).expect("parse");
        assert_eq!(parsed, config);
    }

    #[test]
    fn providers_config_upsert_replaces_in_place() {
        let mut config = ProvidersConfig::default();
        let entry = |cmd: &str| ProviderConfig {
            command: vec![cmd.to_owned()],
            crate_name: None,
            git: None,
            path: None,
        };
        config.upsert("first".to_owned(), entry("first-v1"));
        config.upsert("second".to_owned(), entry("second-v1"));
        config.upsert("first".to_owned(), entry("first-v2"));
        let ids: Vec<&str> = config.providers.iter().map(|(id, _)| id.as_str()).collect();
        assert_eq!(ids, ["first", "second"]);
        assert_eq!(
            config.get("first").map(|p| p.command.clone()),
            Some(vec!["first-v2".to_owned()])
        );
    }

    #[test]
    fn providers_config_rejects_invalid_entries() {
        let dir = tempfile::tempdir().expect("create temp dir");
        let path = dir.path().join("providers.json");

        std::fs::write(&path, "{}").expect("write config");
        assert!(load_providers_config(&path).is_err(), "empty config");

        std::fs::write(&path, r#"{"bedrock": {"command": []}}"#).expect("write config");
        assert!(load_providers_config(&path).is_err(), "empty command");

        std::fs::write(
            &path,
            r#"{"a": {"command": ["x"]}, "a": {"command": ["y"]}}"#,
        )
        .expect("write config");
        assert!(load_providers_config(&path).is_err(), "duplicate ids");

        std::fs::write(&path, "not json").expect("write config");
        assert!(load_providers_config(&path).is_err(), "invalid json");
    }
}
