use std::collections::HashMap;
use std::path::PathBuf;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::Arc;
use std::time::Duration;

use serde_json::{json, Value};
use tokio::sync::RwLock;
use tower_lsp::jsonrpc::Result;
use tower_lsp::lsp_types::*;
use tower_lsp::{Client, LanguageServer};
use tracing::{debug, info};

use crate::dependencies::discover_dependency_roots;
use crate::diagnostics::run_repo_check;
use crate::features::inlay_hints::InlayHintSettings;
use crate::features::{
    code_action, code_lens, completion, hover, inlay_hints, navigation, rename, semantic_tokens,
    signature_help,
};
use crate::stdlib::load_std_index;
use crate::upstream::UpstreamClient;
use crate::workspace::{canonical_path, canonical_uri, Workspace};

#[derive(Debug, Clone)]
pub struct ServerConfig {
    pub blood_bin: String,
    pub enable_upstream: bool,
    pub log_level: String,
    pub code_lens_enabled: bool,
    pub repo_diagnostics: bool,
    pub inlay_hints: InlayHintSettings,
}

impl Default for ServerConfig {
    fn default() -> Self {
        Self {
            blood_bin: "blood".to_string(),
            enable_upstream: true,
            log_level: "warn".to_string(),
            code_lens_enabled: true,
            repo_diagnostics: true,
            inlay_hints: InlayHintSettings::default(),
        }
    }
}

pub struct BloodLanguageServer {
    client: Client,
    config: RwLock<ServerConfig>,
    workspace: Arc<Workspace>,
    upstream: RwLock<Option<Arc<UpstreamClient>>>,
    root_uri: RwLock<Option<Url>>,
    workspace_folders: RwLock<Vec<WorkspaceFolder>>,
    watched_files_dynamic: RwLock<bool>,
    diagnostics_generation: Arc<AtomicU64>,
    published_repo_diagnostics: Arc<RwLock<HashMap<Url, Vec<Diagnostic>>>>,
    completion_cross_check_cache: RwLock<HashMap<String, Option<String>>>,
}

impl BloodLanguageServer {
    pub fn new(client: Client, config: ServerConfig) -> Self {
        Self {
            client,
            config: RwLock::new(config),
            workspace: Arc::new(Workspace::new()),
            upstream: RwLock::new(None),
            root_uri: RwLock::new(None),
            workspace_folders: RwLock::new(Vec::new()),
            watched_files_dynamic: RwLock::new(false),
            diagnostics_generation: Arc::new(AtomicU64::new(0)),
            published_repo_diagnostics: Arc::new(RwLock::new(HashMap::new())),
            completion_cross_check_cache: RwLock::new(HashMap::new()),
        }
    }

    async fn upstream(&self) -> Option<Arc<UpstreamClient>> {
        self.upstream
            .read()
            .await
            .clone()
            .filter(|upstream| upstream.is_alive())
    }

    async fn start_upstream(&self) {
        let cfg = self.config.read().await.clone();
        if !cfg.enable_upstream {
            return;
        }
        let root_uri = self.root_uri.read().await.clone();
        let root_path = root_uri.as_ref().and_then(|u| u.to_file_path().ok());
        let folders = self.workspace_folders.read().await.clone();
        let upstream = UpstreamClient::start(
            &cfg.blood_bin,
            root_path.as_deref(),
            root_uri.as_ref().map(ToString::to_string),
            folders
                .iter()
                .map(|folder| (folder.uri.to_string(), folder.name.clone()))
                .collect(),
            self.client.clone(),
        )
        .await;
        if let Some(upstream) = upstream {
            let upstream = Arc::new(upstream);
            // Replay open buffers so a restarted upstream sees the same
            // documents as the editor.
            for doc in self.workspace.open_docs() {
                upstream
                    .notify(
                        "textDocument/didOpen",
                        json!({
                            "textDocument": {
                                "uri": doc.uri,
                                "languageId": "blood",
                                "version": doc.version.unwrap_or(0),
                                "text": doc.text,
                            }
                        }),
                    )
                    .await;
            }
            *self.upstream.write().await = Some(upstream);
        }
    }

    async fn workspace_roots(&self) -> Vec<PathBuf> {
        let mut roots: Vec<PathBuf> = Vec::new();
        if let Some(root_uri) = self.root_uri.read().await.clone() {
            if let Ok(path) = root_uri.to_file_path() {
                roots.push(canonical_path(&path));
            }
        }
        for folder in self.workspace_folders.read().await.iter() {
            if let Ok(path) = folder.uri.to_file_path() {
                let path = canonical_path(&path);
                if !roots.contains(&path) {
                    roots.push(path);
                }
            }
        }
        roots
    }

    /// Schedule a debounced whole-repository `blood check`. Diagnostics are
    /// published for closed files only; open buffers keep the upstream
    /// compiler's unsaved-text diagnostics. A newer schedule supersedes any
    /// check still waiting or running.
    async fn schedule_repo_diagnostics(&self) {
        let generation = self.diagnostics_generation.fetch_add(1, Ordering::SeqCst) + 1;
        let cfg = self.config.read().await.clone();
        let roots = self.workspace_roots().await;
        if roots.is_empty() {
            return;
        }
        let client = self.client.clone();
        let workspace = self.workspace.clone();
        let generation_counter = self.diagnostics_generation.clone();
        let published = self.published_repo_diagnostics.clone();
        tokio::spawn(async move {
            tokio::time::sleep(Duration::from_millis(350)).await;
            if generation_counter.load(Ordering::SeqCst) != generation {
                return;
            }
            let mut next: HashMap<Url, Vec<Diagnostic>> = if cfg.repo_diagnostics {
                run_repo_check(&cfg.blood_bin, &roots).await
            } else {
                HashMap::new()
            };
            if generation_counter.load(Ordering::SeqCst) != generation {
                return;
            }
            next.retain(|uri, _| !workspace.is_open(uri));
            let previous = {
                let mut guard = published.write().await;
                std::mem::replace(&mut *guard, next.clone())
            };
            for (uri, diagnostics) in &next {
                if previous.get(uri) != Some(diagnostics) {
                    client
                        .publish_diagnostics(uri.clone(), diagnostics.clone(), None)
                        .await;
                }
            }
            for uri in previous.keys() {
                if !next.contains_key(uri) && !workspace.is_open(uri) {
                    client
                        .publish_diagnostics(uri.clone(), Vec::new(), None)
                        .await;
                }
            }
        });
    }

    async fn apply_settings_value(&self, settings: &Value) {
        let root = settings.get("blood").unwrap_or(settings);
        let mut cfg = self.config.write().await;

        if let Some(bin) = root.pointer("/executablePath").and_then(Value::as_str) {
            if !bin.trim().is_empty() {
                cfg.blood_bin = bin.to_string();
            }
        }
        if let Some(enabled) = root.pointer("/codeLens/enable").and_then(Value::as_bool) {
            cfg.code_lens_enabled = enabled;
        }
        if let Some(enabled) = root
            .pointer("/diagnostics/repo")
            .and_then(Value::as_bool)
            .or_else(|| root.pointer("/repoDiagnostics").and_then(Value::as_bool))
        {
            cfg.repo_diagnostics = enabled;
        }
        if let Some(th) = root
            .pointer("/inlayHints/typeHints")
            .and_then(Value::as_bool)
        {
            cfg.inlay_hints.type_hints = th;
        }
        if let Some(ph) = root
            .pointer("/inlayHints/parameterHints")
            .and_then(Value::as_bool)
        {
            cfg.inlay_hints.parameter_hints = ph;
        }
    }
}

#[tower_lsp::async_trait]
impl LanguageServer for BloodLanguageServer {
    async fn initialize(&self, params: InitializeParams) -> Result<InitializeResult> {
        if let Some(init_opts) = &params.initialization_options {
            self.apply_settings_value(init_opts).await;
        }

        let root_uri = params.root_uri.clone().or_else(|| {
            params
                .workspace_folders
                .as_ref()
                .and_then(|wf| wf.first().map(|f| f.uri.clone()))
        });
        let folders = params.workspace_folders.clone().unwrap_or_default();
        *self.root_uri.write().await = root_uri.clone();
        *self.workspace_folders.write().await = folders.clone();
        *self.watched_files_dynamic.write().await = params
            .capabilities
            .workspace
            .as_ref()
            .and_then(|workspace| workspace.did_change_watched_files.as_ref())
            .and_then(|watched| watched.dynamic_registration)
            .unwrap_or(false);

        let mut indexed_roots = Vec::new();
        if let Some(path) = root_uri.as_ref().and_then(|u| u.to_file_path().ok()) {
            indexed_roots.push(canonical_path(&path));
        }
        for folder in &folders {
            if let Ok(path) = folder.uri.to_file_path() {
                let path = canonical_path(&path);
                if !indexed_roots.contains(&path) {
                    indexed_roots.push(path);
                }
            }
        }
        for root in &indexed_roots {
            self.workspace.index_root(root);
        }
        self.workspace
            .index_dependency_roots(&discover_dependency_roots(&indexed_roots));

        {
            let cfg = self.config.read().await.clone();
            if cfg.enable_upstream {
                if let Some(count) = load_std_index(&cfg.blood_bin) {
                    info!(count, "generated std index from installed Blood toolchain");
                }
            }
        }
        self.start_upstream().await;

        let upstream_ver = self
            .upstream()
            .await
            .and_then(|u| u.server_version().map(ToString::to_string));

        let server_version = match upstream_ver {
            Some(v) => format!("{} (blood {})", env!("CARGO_PKG_VERSION"), v),
            None => format!("{} (standalone)", env!("CARGO_PKG_VERSION")),
        };

        Ok(InitializeResult {
            capabilities: ServerCapabilities {
                position_encoding: Some(PositionEncodingKind::UTF16),
                text_document_sync: Some(TextDocumentSyncCapability::Options(
                    TextDocumentSyncOptions {
                        open_close: Some(true),
                        change: Some(TextDocumentSyncKind::FULL),
                        save: Some(TextDocumentSyncSaveOptions::SaveOptions(SaveOptions {
                            include_text: Some(false),
                        })),
                        ..Default::default()
                    },
                )),
                hover_provider: Some(HoverProviderCapability::Simple(true)),
                definition_provider: Some(OneOf::Left(true)),
                references_provider: Some(OneOf::Left(true)),
                document_highlight_provider: Some(OneOf::Left(true)),
                document_symbol_provider: Some(OneOf::Left(true)),
                workspace_symbol_provider: Some(OneOf::Left(true)),
                folding_range_provider: Some(FoldingRangeProviderCapability::Simple(true)),
                completion_provider: Some(CompletionOptions {
                    resolve_provider: Some(false),
                    trigger_characters: Some(vec![".".to_string(), "@".to_string()]),
                    ..Default::default()
                }),
                signature_help_provider: Some(SignatureHelpOptions {
                    trigger_characters: Some(vec!["(".to_string(), ",".to_string()]),
                    retrigger_characters: Some(vec![",".to_string()]),
                    ..Default::default()
                }),
                code_action_provider: Some(CodeActionProviderCapability::Options(
                    CodeActionOptions {
                        code_action_kinds: Some(vec![
                            CodeActionKind::QUICKFIX,
                            CodeActionKind::REFACTOR,
                            CodeActionKind::REFACTOR_REWRITE,
                        ]),
                        ..Default::default()
                    },
                )),
                rename_provider: Some(OneOf::Right(RenameOptions {
                    prepare_provider: Some(true),
                    work_done_progress_options: WorkDoneProgressOptions::default(),
                })),
                inlay_hint_provider: Some(OneOf::Left(true)),
                semantic_tokens_provider: Some(
                    SemanticTokensServerCapabilities::SemanticTokensOptions(
                        SemanticTokensOptions {
                            legend: semantic_tokens::legend(),
                            range: Some(false),
                            full: Some(SemanticTokensFullOptions::Bool(true)),
                            ..Default::default()
                        },
                    ),
                ),
                code_lens_provider: Some(CodeLensOptions {
                    resolve_provider: Some(false),
                }),
                workspace: Some(WorkspaceServerCapabilities {
                    workspace_folders: Some(WorkspaceFoldersServerCapabilities {
                        supported: Some(true),
                        change_notifications: Some(OneOf::Left(true)),
                    }),
                    file_operations: None,
                }),
                ..Default::default()
            },
            server_info: Some(ServerInfo {
                name: "blood-lsp".to_string(),
                version: Some(server_version),
            }),
        })
    }

    async fn initialized(&self, _: InitializedParams) {
        let mode = match self.upstream().await {
            Some(u) => format!(
                "hybrid mode (upstream blood {})",
                u.server_version().unwrap_or("unknown")
            ),
            None => "standalone mode".to_string(),
        };
        info!(%mode, "blood-lsp initialized");
        self.client
            .log_message(MessageType::INFO, format!("blood-lsp ready in {mode}"))
            .await;

        if *self.watched_files_dynamic.read().await {
            let registration = Registration {
                id: "blood-lsp-watched-files".to_string(),
                method: "workspace/didChangeWatchedFiles".to_string(),
                register_options: Some(json!({
                    "watchers": [
                        {
                            "globPattern": "**/*.blood",
                            "kind": 7
                        },
                        {
                            "globPattern": "**/package.lock",
                            "kind": 7
                        }
                    ]
                })),
            };
            if let Err(err) = self.client.register_capability(vec![registration]).await {
                debug!(%err, "failed to register watched-files capability");
            }
        }

        self.schedule_repo_diagnostics().await;
    }

    async fn shutdown(&self) -> Result<()> {
        self.diagnostics_generation.fetch_add(1, Ordering::SeqCst);
        let upstream = self.upstream.write().await.take();
        if let Some(up) = upstream {
            up.shutdown().await;
        }
        Ok(())
    }

    async fn did_change_configuration(&self, params: DidChangeConfigurationParams) {
        let old_bin = self.config.read().await.blood_bin.clone();
        self.apply_settings_value(&params.settings).await;
        let new_bin = self.config.read().await.blood_bin.clone();
        if old_bin != new_bin {
            let _ = load_std_index(&new_bin);
            let old_upstream = self.upstream.write().await.take();
            if let Some(upstream) = old_upstream {
                upstream.shutdown().await;
            }
            self.start_upstream().await;
        }
        self.schedule_repo_diagnostics().await;
    }

    async fn did_change_workspace_folders(&self, params: DidChangeWorkspaceFoldersParams) {
        {
            let mut folders = self.workspace_folders.write().await;
            for removed in &params.event.removed {
                let removed_uri = canonical_uri(&removed.uri);
                folders.retain(|folder| canonical_uri(&folder.uri) != removed_uri);
            }
            for added in &params.event.added {
                let added_uri = canonical_uri(&added.uri);
                if !folders
                    .iter()
                    .any(|folder| canonical_uri(&folder.uri) == added_uri)
                {
                    folders.push(added.clone());
                }
            }
        }
        for removed in &params.event.removed {
            if let Ok(path) = removed.uri.to_file_path() {
                self.workspace.remove_root(&path);
            }
        }
        for added in &params.event.added {
            if let Ok(path) = added.uri.to_file_path() {
                self.workspace.index_root(&path);
            }
        }
        let roots = self.workspace_roots().await;
        self.workspace
            .index_dependency_roots(&discover_dependency_roots(&roots));
        if let Some(up) = self.upstream().await {
            up.notify(
                "workspace/didChangeWorkspaceFolders",
                serde_json::to_value(&params).unwrap_or(Value::Null),
            )
            .await;
        }
        self.schedule_repo_diagnostics().await;
    }

    async fn did_change_watched_files(&self, params: DidChangeWatchedFilesParams) {
        let manifest_changed = params.changes.iter().any(|change| {
            change.uri.path().ends_with("/package.blood")
                || change.uri.path().ends_with("/package.lock")
                || change.uri.path().ends_with("/workspace.blood")
        });
        for change in &params.changes {
            self.workspace
                .refresh_external(&change.uri, change.typ == FileChangeType::DELETED);
        }
        if manifest_changed {
            let roots = self.workspace_roots().await;
            self.workspace
                .index_dependency_roots(&discover_dependency_roots(&roots));
        }
        if let Some(up) = self.upstream().await {
            up.notify(
                "workspace/didChangeWatchedFiles",
                serde_json::to_value(&params).unwrap_or(Value::Null),
            )
            .await;
        }
        self.schedule_repo_diagnostics().await;
    }

    async fn did_open(&self, params: DidOpenTextDocumentParams) {
        let td = params.text_document;
        self.workspace
            .open_doc(td.uri.clone(), td.text.clone(), td.version);
        if self
            .published_repo_diagnostics
            .write()
            .await
            .remove(&canonical_uri(&td.uri))
            .is_some()
        {
            self.client
                .publish_diagnostics(td.uri.clone(), Vec::new(), None)
                .await;
        }

        if let Some(up) = self.upstream().await {
            up.notify(
                "textDocument/didOpen",
                json!({
                    "textDocument": {
                        "uri": td.uri,
                        "languageId": td.language_id,
                        "version": td.version,
                        "text": td.text,
                    }
                }),
            )
            .await;
        }
    }

    async fn did_change(&self, params: DidChangeTextDocumentParams) {
        let uri = params.text_document.uri;
        let version = params.text_document.version;
        let Some(text) = self
            .workspace
            .apply_changes(&uri, &params.content_changes, version)
        else {
            return;
        };

        if let Some(up) = self.upstream().await {
            up.notify(
                "textDocument/didChange",
                json!({
                    "textDocument": { "uri": uri, "version": version },
                    "contentChanges": [{ "text": text }],
                }),
            )
            .await;
        }
    }

    async fn did_save(&self, params: DidSaveTextDocumentParams) {
        self.schedule_repo_diagnostics().await;
        if let Some(up) = self.upstream().await {
            up.notify(
                "textDocument/didSave",
                json!({ "textDocument": { "uri": params.text_document.uri } }),
            )
            .await;
        }
    }

    async fn did_close(&self, params: DidCloseTextDocumentParams) {
        let uri = params.text_document.uri;
        self.workspace.close_doc(&uri);

        if let Some(up) = self.upstream().await {
            up.notify(
                "textDocument/didClose",
                json!({ "textDocument": { "uri": uri } }),
            )
            .await;
        }
        // The closed file now belongs to repo diagnostics again.
        self.schedule_repo_diagnostics().await;
    }

    async fn hover(&self, params: HoverParams) -> Result<Option<Hover>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;

        // 0. Blood keyword & attribute documentation takes priority over enclosing-item hovers
        if let Some(doc) = self.workspace.get(uri) {
            if let Some(h) = hover::provide_keyword_or_attr_hover(&doc, pos) {
                return Ok(Some(h));
            }
        }

        // 1. Try compiler-exact hover from upstream `blood lsp` first
        if let Some(up) = self.upstream().await {
            if let Some(resp) = up
                .request(
                    "textDocument/hover",
                    serde_json::to_value(&params).unwrap_or(Value::Null),
                    Duration::from_secs(3),
                )
                .await
            {
                if let Some(result) = resp.get("result") {
                    if !result.is_null() {
                        if let Ok(h) = serde_json::from_value::<Hover>(result.clone()) {
                            return Ok(Some(h));
                        }
                    }
                }
            }
        }

        // 2. Fallback to rich local/stdlib/keyword hover
        let Some(doc) = self.workspace.get(uri) else {
            return Ok(None);
        };
        Ok(hover::provide_local_hover(&self.workspace, &doc, pos))
    }

    async fn goto_definition(
        &self,
        params: GotoDefinitionParams,
    ) -> Result<Option<GotoDefinitionResponse>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;

        if let Some(up) = self.upstream().await {
            if let Some(resp) = up
                .request(
                    "textDocument/definition",
                    serde_json::to_value(&params).unwrap_or(Value::Null),
                    Duration::from_secs(3),
                )
                .await
            {
                if let Some(result) = resp.get("result") {
                    if !result.is_null() {
                        if let Ok(def) =
                            serde_json::from_value::<GotoDefinitionResponse>(result.clone())
                        {
                            return Ok(Some(def));
                        }
                    }
                }
            }
        }

        let Some(doc) = self.workspace.get(uri) else {
            return Ok(None);
        };
        Ok(
            navigation::provide_local_definition(&self.workspace, &doc, pos)
                .map(GotoDefinitionResponse::Scalar),
        )
    }

    async fn references(&self, params: ReferenceParams) -> Result<Option<Vec<Location>>> {
        let uri = &params.text_document_position.text_document.uri;
        let pos = params.text_document_position.position;
        let Some(doc) = self.workspace.get(uri) else {
            return Ok(None);
        };
        let locs = navigation::provide_references(
            &self.workspace,
            &doc,
            pos,
            params.context.include_declaration,
        );
        Ok(Some(locs))
    }

    async fn document_highlight(
        &self,
        params: DocumentHighlightParams,
    ) -> Result<Option<Vec<DocumentHighlight>>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;
        let Some(doc) = self.workspace.get(uri) else {
            return Ok(None);
        };
        Ok(Some(navigation::provide_document_highlights(
            &self.workspace,
            &doc,
            pos,
        )))
    }

    async fn document_symbol(
        &self,
        params: DocumentSymbolParams,
    ) -> Result<Option<DocumentSymbolResponse>> {
        if let Some(up) = self.upstream().await {
            if let Some(resp) = up
                .request(
                    "textDocument/documentSymbol",
                    serde_json::to_value(&params).unwrap_or(Value::Null),
                    Duration::from_secs(3),
                )
                .await
            {
                if let Some(result) = resp.get("result") {
                    if let Ok(syms) = serde_json::from_value::<Vec<DocumentSymbol>>(result.clone())
                    {
                        if !syms.is_empty() {
                            return Ok(Some(DocumentSymbolResponse::Nested(syms)));
                        }
                    }
                }
            }
        }

        let Some(doc) = self.workspace.get(&params.text_document.uri) else {
            return Ok(None);
        };
        Ok(Some(DocumentSymbolResponse::Nested(
            navigation::provide_local_document_symbols(&doc),
        )))
    }

    async fn symbol(
        &self,
        params: WorkspaceSymbolParams,
    ) -> Result<Option<Vec<SymbolInformation>>> {
        if let Some(up) = self.upstream().await {
            if let Some(resp) = up
                .request(
                    "workspace/symbol",
                    serde_json::to_value(&params).unwrap_or(Value::Null),
                    Duration::from_secs(3),
                )
                .await
            {
                if let Some(result) = resp.get("result") {
                    if let Ok(syms) =
                        serde_json::from_value::<Vec<SymbolInformation>>(result.clone())
                    {
                        if !syms.is_empty() {
                            return Ok(Some(syms));
                        }
                    }
                }
            }
        }

        Ok(Some(navigation::provide_local_workspace_symbols(
            &self.workspace,
            &params.query,
        )))
    }

    async fn folding_range(&self, params: FoldingRangeParams) -> Result<Option<Vec<FoldingRange>>> {
        if let Some(up) = self.upstream().await {
            if let Some(resp) = up
                .request(
                    "textDocument/foldingRange",
                    serde_json::to_value(&params).unwrap_or(Value::Null),
                    Duration::from_secs(3),
                )
                .await
            {
                if let Some(result) = resp.get("result") {
                    if let Ok(ranges) = serde_json::from_value::<Vec<FoldingRange>>(result.clone())
                    {
                        if !ranges.is_empty() {
                            return Ok(Some(ranges));
                        }
                    }
                }
            }
        }

        let Some(doc) = self.workspace.get(&params.text_document.uri) else {
            return Ok(None);
        };
        Ok(Some(navigation::provide_local_folding_ranges(&doc)))
    }

    async fn completion(&self, params: CompletionParams) -> Result<Option<CompletionResponse>> {
        let uri = &params.text_document_position.text_document.uri;
        let pos = params.text_document_position.position;
        let Some(doc) = self.workspace.get(uri) else {
            return Ok(None);
        };
        let mut items = completion::provide_completions(&self.workspace, &doc, pos);

        // Native hover is too sparse to filter candidates, but when it does
        // confirm a partially typed member it is compiler-exact evidence.
        // Use it only as a bounded boost/enrichment signal, with a cache
        // keyed by document version and token position.
        let offset = doc.parsed.line_index.position_to_offset(&doc.text, pos);
        let prefix = &doc.text[..offset.min(doc.text.len())];
        let partial_start = prefix
            .rfind(|c: char| !(c.is_ascii_alphanumeric() || c == '_'))
            .map(|i| i + 1)
            .unwrap_or(0);
        let partial = &prefix[partial_start..];
        if !partial.is_empty()
            && partial_start > 0
            && prefix[..partial_start].trim_end().ends_with('.')
        {
            let cache_key = format!(
                "{}:{}:{}:{}:{}",
                doc.uri,
                doc.version.unwrap_or(0),
                pos.line,
                pos.character,
                partial
            );
            let cached = self
                .completion_cross_check_cache
                .read()
                .await
                .get(&cache_key)
                .cloned();
            let hover_text = match cached {
                Some(value) => value,
                None => {
                    let value = if let Some(up) = self.upstream().await {
                        up.request(
                            "textDocument/hover",
                            json!({
                                "textDocument": { "uri": uri },
                                "position": pos,
                            }),
                            Duration::from_millis(50),
                        )
                        .await
                        .and_then(|resp| {
                            resp.pointer("/result/contents/value")
                                .and_then(Value::as_str)
                                .map(ToString::to_string)
                        })
                    } else {
                        None
                    };
                    self.completion_cross_check_cache
                        .write()
                        .await
                        .insert(cache_key, value.clone());
                    value
                }
            };
            if let Some(hover_text) = hover_text {
                for item in &mut items {
                    if item.label.starts_with(partial)
                        && (hover_text.contains(&format!(".{}", item.label))
                            || hover_text.contains(&format!("fn {}", item.label))
                            || hover_text.contains(&format!(" {}(", item.label)))
                    {
                        item.sort_text = Some(format!("0_00_{}", item.label));
                        if item.detail.is_none() {
                            item.detail = Some(hover_text.clone());
                        }
                    }
                }
                items.sort_by(|a, b| {
                    a.sort_text
                        .as_deref()
                        .unwrap_or("9")
                        .cmp(b.sort_text.as_deref().unwrap_or("9"))
                        .then_with(|| a.label.cmp(&b.label))
                });
            }
        }
        Ok(Some(CompletionResponse::Array(items)))
    }

    async fn signature_help(&self, params: SignatureHelpParams) -> Result<Option<SignatureHelp>> {
        let uri = &params.text_document_position_params.text_document.uri;
        let pos = params.text_document_position_params.position;
        let Some(doc) = self.workspace.get(uri) else {
            return Ok(None);
        };
        Ok(signature_help::provide_signature_help(
            &self.workspace,
            &doc,
            pos,
        ))
    }

    async fn code_action(&self, params: CodeActionParams) -> Result<Option<CodeActionResponse>> {
        let Some(doc) = self.workspace.get(&params.text_document.uri) else {
            return Ok(None);
        };
        let actions = code_action::provide_code_actions(&self.workspace, &doc, &params);
        debug!(count = actions.len(), "computed code actions");
        Ok(Some(actions))
    }

    async fn prepare_rename(
        &self,
        params: TextDocumentPositionParams,
    ) -> Result<Option<PrepareRenameResponse>> {
        let Some(doc) = self.workspace.get(&params.text_document.uri) else {
            return Ok(None);
        };
        Ok(rename::prepare_rename(
            &self.workspace,
            &doc,
            params.position,
        ))
    }

    async fn rename(&self, params: RenameParams) -> Result<Option<WorkspaceEdit>> {
        let uri = &params.text_document_position.text_document.uri;
        let pos = params.text_document_position.position;
        let Some(doc) = self.workspace.get(uri) else {
            return Ok(None);
        };
        Ok(rename::provide_rename(
            &self.workspace,
            &doc,
            pos,
            &params.new_name,
        ))
    }

    async fn inlay_hint(&self, params: InlayHintParams) -> Result<Option<Vec<InlayHint>>> {
        let Some(doc) = self.workspace.get(&params.text_document.uri) else {
            return Ok(None);
        };
        let settings = self.config.read().await.inlay_hints.clone();
        Ok(Some(inlay_hints::provide_inlay_hints(
            &self.workspace,
            &doc,
            params.range,
            &settings,
        )))
    }

    async fn semantic_tokens_full(
        &self,
        params: SemanticTokensParams,
    ) -> Result<Option<SemanticTokensResult>> {
        let Some(doc) = self.workspace.get(&params.text_document.uri) else {
            return Ok(None);
        };
        let tokens = semantic_tokens::provide_semantic_tokens(&self.workspace, &doc);
        Ok(Some(SemanticTokensResult::Tokens(tokens)))
    }

    async fn code_lens(&self, params: CodeLensParams) -> Result<Option<Vec<CodeLens>>> {
        if !self.config.read().await.code_lens_enabled {
            return Ok(Some(Vec::new()));
        }
        let Some(doc) = self.workspace.get(&params.text_document.uri) else {
            return Ok(None);
        };
        Ok(Some(code_lens::provide_code_lenses(&doc)))
    }
}
