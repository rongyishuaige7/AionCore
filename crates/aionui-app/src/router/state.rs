//! Module-level router states + their builders.
//!
//! `ModuleStates` is the bundle returned by `build_module_states`; each
//! `build_*_state` constructs one `*RouterState` from `AppServices`.

use std::sync::Arc;
use std::time::Instant;

use aionui_ai_agent::{AgentRouterState, AgentService, IWorkerTaskManager, RemoteAgentRouterState, RemoteAgentService};
use aionui_assistant::{
    AssistantAgentCatalogPort, AssistantError, AssistantRouterState, AssistantService, BuiltinAssistantRegistry,
};
use aionui_auth::extract_token_from_ws_headers;
use aionui_channel::ChannelRouterState;
use aionui_common::AgentKillReason;
use aionui_conversation::{ConversationRouterState, ConversationService};
use aionui_cron::{CronEventEmitter, CronRouterState, service::CronServiceDeps};
use aionui_db::{
    IAgentMetadataRepository, IAssistantDefinitionRepository, IAssistantOverlayRepository,
    IAssistantOverrideRepository, IAssistantPreferenceRepository, IAssistantRepository, IConversationRepository,
    IProviderRepository, SqliteAgentMetadataRepository, SqliteAssistantDefinitionRepository,
    SqliteAssistantOverlayRepository, SqliteAssistantOverrideRepository, SqliteAssistantPreferenceRepository,
    SqliteAssistantRepository, SqliteClientPreferenceRepository, SqliteConversationRepository,
    SqliteFeedbackDiagnosticsRepository, SqliteProviderRepository, SqliteRemoteAgentRepository,
    SqliteSettingsRepository,
};
use aionui_extension::{
    AssistantRuleDispatcher, ExtensionRegistry, ExtensionRouterState, ExtensionStateStore, ExternalPathsManager,
    HubIndexManager, HubInstaller, HubRouterState, SkillRouterState, resolve_install_target_dir_for_data_dir,
    resolve_scan_paths_for_data_dir, resolve_state_file_path,
};
use aionui_file::{FileRouterState, FileService, SnapshotService};
use aionui_mcp::{
    AionrsAdapter, AionuiAdapter, ClaudeAdapter, CodeBuddyAdapter, CodexAdapter, GeminiAdapter, McpAgentAdapter,
    McpConfigService, McpConnectionTestService, McpRouterState, McpSyncService, OpencodeAdapter, QwenAdapter,
};
use aionui_office::{ConversionService, OfficeRouterState, OfficecliWatchManager, ProxyService};
use aionui_project::{ProjectRouterState, ProjectService};
use aionui_realtime::{MessageRouter, TokenUserResolver, WsHandlerState};
use aionui_role::{RoleError, RoleRouterState, RoleService};
use aionui_session_message::drainer::Drainer;
use aionui_session_message::state::SessionMessageRouterState;
use aionui_session_message::targets::MentionableTargets;
use aionui_shell::ShellRouterState;
use aionui_sidebar::{ArchiveTeardownPorts, SidebarRouterState, SidebarService};
use aionui_skill_runtime::{SkillRuntimeRouterState, SkillRuntimeService};
use aionui_system::{
    ClientPrefService, ConnectionTestRouterState, ConnectionTestService, FeedbackDiagnosticsService, ModelFetchService,
    ProtocolDetectionService, ProviderService, RuntimePrepareService, SettingsService, SystemRouterState,
    VersionCheckService,
};
use aionui_team::{
    AgentTurnCancellationPort, AgentTurnExecutionPort, NativeSlashCommandPort, TeamAssistantCatalogEntry,
    TeamAssistantCatalogPort, TeamConversationProvisioningPort, TeamProjectionMessageStore, TeamRouterState,
    TeamSessionService,
};

use crate::config::{IdentityMode, derive_encryption_key};
use crate::router::team_capability_resolver::TeamCapabilityResolver;
use crate::router::team_conversation_adapters::TeamConversationAdapters;
use crate::services::AppServices;

#[derive(Debug)]
pub struct RouterBuildError {
    stage: &'static str,
    message: &'static str,
    source: Option<anyhow::Error>,
}

impl RouterBuildError {
    pub fn new(stage: &'static str, message: &'static str) -> Self {
        Self {
            stage,
            message,
            source: None,
        }
    }

    pub fn with_source(mut self, source: impl Into<anyhow::Error>) -> Self {
        self.source = Some(source.into());
        self
    }

    pub fn stage(&self) -> &'static str {
        self.stage
    }

    pub fn message(&self) -> &'static str {
        self.message
    }
}

/// Map an assistant bootstrap failure to a router build error.
///
/// A [`AssistantError::ConcurrentBootstrapContention`] is benign and recoverable
/// (a transient concurrent-startup race), so it gets a distinct boundary stage
/// (`router.assistant.bootstrap.concurrency_contended`) that AionUi maps to a
/// gentle "retry/restart" message instead of the "local data corruption" false
/// alarm. The boundary code stays `BOOTSTRAP_SERVER_FAILED`; only the stage
/// differs (Sentry 135525166). All other errors keep the original stage.
fn assistant_bootstrap_build_error(error: AssistantError) -> RouterBuildError {
    if matches!(error, AssistantError::ConcurrentBootstrapContention(_)) {
        RouterBuildError::new(
            "router.assistant.bootstrap.concurrency_contended",
            "assistant storage bootstrap contended under concurrent startup",
        )
        .with_source(error)
    } else {
        RouterBuildError::new("router.assistant.bootstrap", "failed to bootstrap assistant storage").with_source(error)
    }
}

impl std::fmt::Display for RouterBuildError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}: {}", self.stage, self.message)
    }
}

impl std::error::Error for RouterBuildError {
    fn source(&self) -> Option<&(dyn std::error::Error + 'static)> {
        self.source
            .as_ref()
            .map(|source| source.as_ref() as &(dyn std::error::Error + 'static))
    }
}

/// All module-level router states bundled into a single struct.
///
/// Reduces parameter bloat on router constructors and makes it easy for
/// tests to override individual modules.
pub struct ModuleStates {
    pub system: SystemRouterState,
    pub conversation: ConversationRouterState,
    pub remote_agent: RemoteAgentRouterState,
    pub agent: AgentRouterState,

    pub connection_test: ConnectionTestRouterState,
    pub file: FileRouterState,
    pub project: ProjectRouterState,
    pub sidebar: SidebarRouterState,
    pub role: RoleRouterState,
    pub mcp: McpRouterState,
    pub extension: ExtensionRouterState,
    pub hub: HubRouterState,
    pub skill: SkillRouterState,
    pub channel: ChannelRouterState,
    pub team: TeamRouterState,
    pub session_message: SessionMessageRouterState,
    pub skill_runtime: SkillRuntimeRouterState,
    pub cron: CronRouterState,
    pub office: OfficeRouterState,
    pub shell: ShellRouterState,
    pub assistant: AssistantRouterState,
}

fn default_allowed_roots(work_dir: Option<&std::path::Path>) -> Vec<std::path::PathBuf> {
    let mut roots = vec![
        std::env::temp_dir(),
        dirs::home_dir().unwrap_or_else(std::env::temp_dir),
    ];
    // Auto-provisioned per-conversation workspaces live under
    // `{work_dir}/conversations/{label}-temp-{id}/`. On Windows the
    // operator may put `work_dir` on a separate drive (e.g. `X:\AionUi`)
    // that's neither under `temp_dir` nor `home_dir`. Including `work_dir`
    // keeps temp workspaces on the default allowlist without widening it
    // to unrelated paths.
    if let Some(wd) = work_dir
        && !wd.as_os_str().is_empty()
        && !roots.iter().any(|r| r == wd)
    {
        roots.push(wd.to_path_buf());
    }
    roots
}

fn build_module_state_phase<T>(boot: &Instant, phase: &'static str, build: impl FnOnce() -> T) -> T {
    tracing::info!(
        elapsed_ms = boot.elapsed().as_millis(),
        phase,
        "startup: module state phase started"
    );
    let value = build();
    tracing::info!(
        elapsed_ms = boot.elapsed().as_millis(),
        phase,
        "startup: module state phase completed"
    );
    value
}

/// Components needed to start the channel orchestrator.
///
/// Returned alongside `ChannelRouterState` by `build_channel_state`.
/// The caller must spawn the orchestrator as a background task.
pub struct ChannelOrchestratorComponents {
    pub orchestrator: aionui_channel::orchestrator::ChannelOrchestrator,
    pub message_rx: tokio::sync::mpsc::Receiver<aionui_channel::types::UnifiedIncomingMessage>,
    pub confirm_rx: tokio::sync::mpsc::Receiver<(String, String)>,
    pub manager: Arc<aionui_channel::manager::ChannelManager>,
    pub plugin_factory: Arc<aionui_channel::manager::PluginFactory>,
    pub owner_user_id: Option<String>,
}

/// Build all default `ModuleStates` from application services.
pub async fn build_module_states(
    services: &AppServices,
) -> Result<(ModuleStates, ChannelOrchestratorComponents), RouterBuildError> {
    let boot = Instant::now();
    tracing::info!("startup: module state build started");

    let (ext_state, hub_state, mut skill_state) = build_extension_states(services).await;
    tracing::info!(
        elapsed_ms = boot.elapsed().as_millis(),
        "startup: extension states built"
    );

    let scan_paths = resolve_scan_paths_for_data_dir(&services.data_dir);
    if let Err(error) = ext_state.registry.initialize_with_scan_paths(scan_paths).await {
        tracing::warn!(
            code = "BOOTSTRAP_DEGRADED_EXTENSION_REGISTRY",
            stage = "extension.registry.initialize",
            error = %error,
            "extension registry initialize failed"
        );
    }
    tracing::info!(
        elapsed_ms = boot.elapsed().as_millis(),
        "startup: extension registry initialized"
    );

    let assistant = build_assistant_state(services);
    if services.identity_mode.is_local() {
        assistant
            .service
            .bootstrap_assistant_storage()
            .await
            .map_err(assistant_bootstrap_build_error)?;
    } else {
        assistant
            .service
            .bootstrap_assistant_storage_external()
            .await
            .map_err(assistant_bootstrap_build_error)?;
    }
    let cron = build_cron_state(services);
    // Cron builds its own ConversationService (not a clone of the shared one),
    // so wire the assistant rule dispatcher here — otherwise scheduled runs
    // resolve empty rules. Mirrors the interactive path in build_conversation_state.
    cron.conversation_service
        .with_assistant_dispatcher(assistant.service.clone() as Arc<dyn AssistantRuleDispatcher>);
    let role_governance = Arc::new(RoleGovernanceAdapter {
        roles: services.role_service.clone(),
        cron: cron.cron_service.clone(),
        conversation: services.conversation_service.clone(),
        conversations: services.conversation_repo.clone(),
        task_manager: services.worker_task_manager.clone(),
    });
    assistant
        .service
        .with_runtime_sync_port(role_governance.clone() as Arc<dyn aionui_assistant::AssistantRuntimeSyncPort>);
    cron.cron_service
        .set_role_proposal_port(role_governance.clone() as Arc<dyn aionui_cron::CronRoleProposalPort>);
    cron.cron_service.init().await;
    cron.cron_service.spawn_sleep_watch();
    spawn_role_dreamer_loop(role_governance.clone());
    spawn_role_phrase_loop(role_governance.clone());
    tracing::info!(
        elapsed_ms = boot.elapsed().as_millis(),
        "startup: cron state initialized"
    );

    // The agent catalog already hydrated at startup (see `lib.rs`).
    // Extension-contributed rows will land in `agent_metadata` in a
    // later step; for now we rely on the builtin + internal seed rows.

    let dispatcher: Arc<dyn AssistantRuleDispatcher> = assistant.service.clone();
    skill_state.assistant_dispatcher = Some(dispatcher);

    let generated_assistant_materializer: Arc<
        dyn aionui_channel::channel_settings::ChannelGeneratedAssistantMaterializer,
    > = Arc::new(GeneratedAssistantMaterializerAdapter {
        assistant: assistant.service.clone(),
    });
    let (channel_state, channel_components) = build_channel_state(
        services,
        ext_state.registry.clone(),
        Some(generated_assistant_materializer),
    )
    .await;
    tracing::info!(elapsed_ms = boot.elapsed().as_millis(), "startup: channel state built");

    let backend_binary_path = services.backend_binary_path();
    tracing::info!(
        elapsed_ms = boot.elapsed().as_millis(),
        "startup: backend binary path resolved"
    );

    let pool = services.database.pool().clone();
    let provider_repo: Arc<dyn IProviderRepository> = Arc::new(SqliteProviderRepository::new(pool.clone()));
    let encryption_key = derive_encryption_key(&services.encryption_secret_raw);
    let agent_service = AgentService::new(
        services.agent_registry.clone(),
        services.event_bus.clone(),
        provider_repo,
        encryption_key,
        services.data_dir.clone(),
    );
    services
        .conversation_service
        .with_agent_availability_feedback(agent_service.availability_feedback_port());
    tracing::info!(elapsed_ms = boot.elapsed().as_millis(), "startup: agent service built");

    tracing::info!(
        elapsed_ms = boot.elapsed().as_millis(),
        "startup: module states bundle started"
    );
    let states = ModuleStates {
        system: build_module_state_phase(&boot, "system", || build_system_state(services)),
        conversation: build_module_state_phase(&boot, "conversation", || {
            build_conversation_state(
                services,
                Some(cron.cron_service.clone()),
                Some(assistant.service.clone() as Arc<dyn AssistantRuleDispatcher>),
            )
        }),
        remote_agent: build_module_state_phase(&boot, "remote_agent", || build_remote_agent_state(services)),
        agent: build_module_state_phase(&boot, "agent", || AgentRouterState {
            agent_registry: services.agent_registry.clone(),
            service: agent_service,
        }),
        connection_test: build_module_state_phase(&boot, "connection_test", build_connection_test_state),
        file: build_module_state_phase(&boot, "file", || build_file_state(services))?,
        project: build_module_state_phase(&boot, "project", || build_project_state(services)),
        sidebar: build_module_state_phase(&boot, "sidebar", || build_sidebar_state(services)),
        role: build_module_state_phase(&boot, "role", || {
            build_role_state(
                services,
                role_governance.clone() as Arc<dyn aionui_role::RoleExternalPort>,
            )
        }),
        mcp: build_module_state_phase(&boot, "mcp", || build_mcp_state(services)),
        extension: ext_state,
        hub: hub_state,
        skill: skill_state,
        channel: channel_state,
        team: build_module_state_phase(&boot, "team", || {
            build_team_state(
                services,
                Some(cron.cron_service.clone()),
                backend_binary_path.clone(),
                assistant.service.clone(),
            )
        }),
        session_message: build_module_state_phase(&boot, "session_message", || build_session_message_state(services)),
        skill_runtime: build_module_state_phase(&boot, "skill_runtime", || build_skill_runtime_state(services)),
        cron,
        office: build_module_state_phase(&boot, "office", || build_office_state(services)),
        shell: build_module_state_phase(&boot, "shell", || build_shell_state(services)),
        assistant,
    };
    tracing::info!(
        elapsed_ms = boot.elapsed().as_millis(),
        "startup: module state build completed"
    );
    // Late-inject the sidebar's remove-project ports: the team service is built
    // after the sidebar state above, so the wiring cannot happen inside
    // `build_sidebar_state`. `set_remove_project_ports` is set-once.
    states
        .sidebar
        .service
        .set_remove_project_ports(Arc::new(RemoveProjectAdapter {
            conversation: services.conversation_service.clone(),
            team: states.team.service.clone(),
            project: services.project_service.clone(),
        }));
    // Same late-injection as above: the archive paths release the agent runtime
    // via the worker task manager (per-conversation kill) and the team service
    // (team runtime + member kills), neither of which exists when the sidebar
    // state is built. `set_archive_teardown_ports` is set-once.
    states
        .sidebar
        .service
        .set_archive_teardown_ports(Arc::new(ArchiveTeardownAdapter {
            task_manager: services.worker_task_manager.clone(),
            team: states.team.service.clone(),
        }));
    // And once more: a follow-up set by a team member comes due in the
    // scheduler, which is built before the team service it has to hand the
    // note to. `set_inbox_port` is set-once.
    states.cron.cron_service.set_inbox_port(Arc::new(TeamInboxCronPort {
        team: states.team.service.clone(),
    }));
    states
        .conversation
        .service
        .recover_stale_runtime_state_on_startup()
        .await;
    if services.identity_mode != IdentityMode::AionPro {
        reconcile_drifted_role_threads(&role_governance).await;
    }

    Ok((states, channel_components))
}

/// Cross-session messaging state, plus the process's single drainer.
///
/// The drainer is spawned here rather than in `routes.rs` because this is where
/// this crate already starts background work — see
/// `spawn_assistant_mcp_binding_watcher`, called from `build_assistant_state`.
/// Channel A's state. Read-only, so it takes the conversation repo (for the
/// snapshot allow-list), the skill paths + repo (to resolve and read), and the
/// runtime token service (to authenticate). Deliberately NOT the skill WRITE
/// surface's state: this domain can never import, delete, or enable a skill.
pub fn build_skill_runtime_state(services: &AppServices) -> SkillRuntimeRouterState {
    SkillRuntimeRouterState {
        service: Arc::new(SkillRuntimeService::new(
            services.conversation_repo.clone(),
            services.skill_paths.clone(),
            services.skill_repo.clone(),
        )),
        runtime_token_service: services.runtime_token_service.clone(),
    }
}

pub fn build_session_message_state(services: &AppServices) -> SessionMessageRouterState {
    let state = SessionMessageRouterState {
        service: services.session_message_service.clone(),
        targets: Arc::new(MentionableTargets::new(
            services.conversation_repo.clone(),
            // `ProjectService` is `#[derive(Clone)]` and cheap to clone.
            Arc::new(services.project_service.clone()),
        )),
        runtime_token_service: services.runtime_token_service.clone(),
    };

    // ONE drainer for the whole process — not one per target, not one per
    // message. Both `DeliverySink` and `DrainGate` are implemented by the same
    // service, hence the same Arc twice.
    Arc::new(Drainer::new(
        services.session_message_queue.clone(),
        services.session_message_service.clone(),
        services.session_message_service.clone(),
    ))
    .spawn(services.session_message_notify.clone());

    state
}

/// Build the default `AssistantRouterState` from application services.
pub fn build_assistant_state(services: &AppServices) -> AssistantRouterState {
    #[derive(Clone)]
    struct RegistryAssistantAgentCatalog {
        registry: Arc<aionui_ai_agent::AgentRegistry>,
    }

    #[async_trait::async_trait]
    impl AssistantAgentCatalogPort for RegistryAssistantAgentCatalog {
        async fn list_management_agents(
            &self,
            user_id: &str,
        ) -> Result<Vec<aionui_api_types::AgentManagementRow>, AssistantError> {
            self.registry
                .list_management_rows_for_user(user_id)
                .await
                .map_err(|error| AssistantError::Internal(format!("agent catalog unavailable: {error}")))
        }
    }

    let pool = services.database.pool().clone();
    let definition_repo: Arc<dyn IAssistantDefinitionRepository> =
        Arc::new(SqliteAssistantDefinitionRepository::new(pool.clone()));
    let state_repo: Arc<dyn IAssistantOverlayRepository> =
        Arc::new(SqliteAssistantOverlayRepository::new(pool.clone()));
    let preference_repo: Arc<dyn IAssistantPreferenceRepository> =
        Arc::new(SqliteAssistantPreferenceRepository::new(pool.clone()));
    let repo: Arc<dyn IAssistantRepository> = Arc::new(SqliteAssistantRepository::new(pool.clone()));
    let override_repo: Arc<dyn IAssistantOverrideRepository> =
        Arc::new(SqliteAssistantOverrideRepository::new(pool.clone()));
    // Used by `AssistantService::resolve_default_agent_type` to infer a
    // working `agent_id` from the configured provider list when
    // the caller does not supply one (ELECTRON-1J1 / 1KV).
    let provider_repo: Arc<dyn IProviderRepository> = Arc::new(SqliteProviderRepository::new(pool.clone()));
    let builtin = Arc::new(BuiltinAssistantRegistry::load());
    // Pin user_data_dir to the runtime-resolved data directory so dev /
    // packaged / multi-instance launches all keep their assistant rule files
    // alongside the matching SQLite database (avoiding the historical bug
    // where dev wrote rules to the release `~/.aionui/` while the db lived
    // under `~/.aionui-dev/`).
    let service = Arc::new(AssistantService::new(
        pool,
        aionui_assistant::service::AssistantServiceDeps {
            definition_repo,
            state_repo,
            preference_repo,
            repo,
            override_repo,
            provider_repo,
            builtin,
            agent_catalog: Some(Arc::new(RegistryAssistantAgentCatalog {
                registry: services.agent_registry.clone(),
            })),
        },
        services.data_dir.clone(),
    ));
    service.with_event_broadcaster(services.event_bus.clone());
    AssistantRouterState { service }
}

/// Build the default `SystemRouterState` from application services.
pub fn build_system_state(services: &AppServices) -> SystemRouterState {
    let encryption_key = derive_encryption_key(&services.encryption_secret_raw);
    let pool = services.database.pool().clone();
    let provider_repo = Arc::new(SqliteProviderRepository::new(pool.clone()));
    let http_client = reqwest::Client::new();

    let client_pref_repo = Arc::new(SqliteClientPreferenceRepository::new(pool.clone()));
    let keep_awake_controller = Arc::new(aionui_system::SystemKeepAwakeController::new());
    let client_pref_service = if services.identity_mode.is_local() {
        ClientPrefService::with_keep_awake_controller(client_pref_repo, keep_awake_controller, "system_default_user")
    } else {
        ClientPrefService::with_keep_awake_controller_without_restore(client_pref_repo, keep_awake_controller)
    };

    SystemRouterState {
        settings_service: SettingsService::new(Arc::new(SqliteSettingsRepository::new(pool.clone()))),
        client_pref_service,
        provider_service: ProviderService::new(provider_repo.clone(), encryption_key),
        model_fetch_service: ModelFetchService::new(provider_repo, encryption_key, http_client.clone()),
        protocol_detection_service: ProtocolDetectionService::new(http_client.clone()),
        version_check_service: VersionCheckService::new(http_client, env!("CARGO_PKG_VERSION").to_owned()),
        runtime_prepare_service: RuntimePrepareService::new(services.event_bus.clone()),
        feedback_diagnostics_service: FeedbackDiagnosticsService::new(Arc::new(
            SqliteFeedbackDiagnosticsRepository::new(pool),
        )),
    }
}

/// Build the default `ConversationRouterState` from application services.
pub fn build_conversation_state(
    services: &AppServices,
    cron_service: Option<Arc<aionui_cron::service::CronService>>,
    assistant_dispatcher: Option<Arc<dyn AssistantRuleDispatcher>>,
) -> ConversationRouterState {
    let conversation_service = services.conversation_service.clone();
    if let Some(dispatcher) = assistant_dispatcher {
        conversation_service.with_assistant_dispatcher(dispatcher);
    }
    // A conversation started with a resident role opens with who it is.
    conversation_service.with_role_port(Arc::new(RoleServiceConversationPort {
        roles: role_team_port(services),
        conversations: conversation_service.conversation_repo().clone(),
        cron: cron_service.clone(),
    }));
    if let Some(cron_service) = cron_service {
        conversation_service.with_delete_hook(cron_service.clone());
    }
    ConversationRouterState {
        service: conversation_service,
        task_manager: services.worker_task_manager.clone(),
        active_leases: services.active_lease_registry.clone(),
    }
}

/// Build the default `RemoteAgentRouterState` from application services.
pub fn build_remote_agent_state(services: &AppServices) -> RemoteAgentRouterState {
    let encryption_key = derive_encryption_key(&services.encryption_secret_raw);
    let pool = services.database.pool().clone();
    let repo = Arc::new(SqliteRemoteAgentRepository::new(pool));
    RemoteAgentRouterState {
        service: Arc::new(RemoteAgentService::new(repo, encryption_key)),
    }
}

/// Build the default `ConnectionTestRouterState`.
pub fn build_connection_test_state() -> ConnectionTestRouterState {
    ConnectionTestRouterState {
        service: ConnectionTestService::new(reqwest::Client::new()),
    }
}

/// Build the default `FileRouterState` from application services.
pub fn build_file_state(services: &AppServices) -> Result<FileRouterState, RouterBuildError> {
    let broadcaster = services.event_bus.clone();
    let allowed_roots = default_allowed_roots(Some(services.work_dir.as_path()));
    let file_service = Arc::new(FileService::new(broadcaster.clone(), allowed_roots.clone()));
    let snapshot_service = Arc::new(SnapshotService::new());
    // Shell-backed capabilities for `/api/fs/reveal` (open enclosing folder) and
    // `/api/fs/open-system` (open with the default application): adapters over one
    // shared shell service, injected as the file crate's ports so aionui-file stays
    // free of a shell dependency.
    let shell = Arc::new(aionui_shell::ShellService::new(Arc::new(
        aionui_shell::DefaultSystemOpener,
    )));
    let revealer: aionui_file::ItemRevealerRef = Arc::new(super::item_revealer::ShellItemRevealer::new(shell.clone()));
    let system_opener: aionui_file::SystemFileOpenerRef =
        Arc::new(super::system_file_opener::ShellSystemFileOpener::new(shell.clone()));
    // Clipboard capability for `/api/fs/copy-absolute-path`: the backend resolves
    // the path and writes it to the clipboard itself, so the abs never returns.
    let clipboard: aionui_file::ClipboardWriterRef =
        Arc::new(super::clipboard_writer::ShellClipboardWriter::new(shell));
    Ok(FileRouterState {
        file_service,
        snapshot_service,
        project: Arc::new(services.project_service.clone()),
        revealer,
        system_opener,
        clipboard,
        allowed_roots,
    })
}

/// Build the project control-plane router state from application services.
pub fn build_project_state(services: &AppServices) -> ProjectRouterState {
    ProjectRouterState {
        project: Arc::new(services.project_service.clone()),
    }
}

/// Build the sidebar read/ordering router state from application services.
/// The sidebar store and ordering store share the app-wide pool; `work_dir` is
/// the conversation temp-workspace root used for path classification (must match
/// `ProjectService`'s temp root).
pub fn build_sidebar_state(services: &AppServices) -> SidebarRouterState {
    let sidebar_store: Arc<dyn aionui_db::ISidebarStore> =
        Arc::new(aionui_db::SqliteSidebarStore::new(services.database.pool().clone()));
    let service = SidebarService::new(
        sidebar_store,
        services.user_order_store.clone(),
        services.work_dir.join("conversations"),
    );
    SidebarRouterState {
        service: Arc::new(service),
    }
}

/// Resident roles live as plain files under `<data_dir>/roles`. The service is
/// a stateless view over that directory, so the HTTP routes and the team
/// runtime may each hold their own instance.
fn role_service(services: &AppServices) -> Arc<RoleService> {
    services.role_service.clone()
}

/// Build the resident-role router state from application services.
pub fn build_role_state(services: &AppServices, external: Arc<dyn aionui_role::RoleExternalPort>) -> RoleRouterState {
    RoleRouterState::with_external(role_service(services), external)
}

/// Adapts the role service to the team runtime's [`aionui_team::TeamRolePort`],
/// keyed by the assistant id a member was spawned from, without the team crate
/// depending on the role crate.
struct RoleServiceTeamPort {
    service: Arc<RoleService>,
    assistant_definitions: Arc<dyn IAssistantDefinitionRepository>,
}

fn role_team_port(services: &AppServices) -> RoleServiceTeamPort {
    RoleServiceTeamPort {
        service: role_service(services),
        assistant_definitions: Arc::new(SqliteAssistantDefinitionRepository::new(
            services.database.pool().clone(),
        )),
    }
}

pub(crate) fn summarize_role_charter(charter: &str) -> String {
    let first_line = charter
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())
        .unwrap_or_default();
    let trimmed: String = first_line.chars().take(100).collect();
    if first_line.chars().count() > 100 {
        format!("{trimmed}…")
    } else {
        trimmed
    }
}

#[async_trait::async_trait]
impl aionui_team::TeamRolePort for RoleServiceTeamPort {
    async fn role_brief(&self, assistant_id: &str) -> Result<Option<aionui_team::TeamRoleBrief>, String> {
        let playbook = self.service.prompt_playbook(assistant_id).await.unwrap_or_default();
        let boss_profile = self.service.boss_profile().await.unwrap_or_default();
        let role = match self.service.find(assistant_id).await {
            Ok(Some(role)) => role,
            Ok(None) | Err(RoleError::InvalidId(_)) => return Ok(None),
            Err(error) => return Err(error.to_string()),
        };

        let mut colleagues = Vec::new();
        if let Ok(all_roles) = self.service.list().await {
            let defs = self.assistant_definitions.list().await.unwrap_or_default();
            for peer in all_roles {
                if peer.id == role.id {
                    continue;
                }
                let name = defs
                    .iter()
                    .find(|def| def.assistant_id == peer.id)
                    .map(|def| def.name.trim())
                    .filter(|name| !name.is_empty())
                    .unwrap_or(&peer.id)
                    .to_owned();
                colleagues.push(aionui_team::TeamRolePeer {
                    role_id: peer.id,
                    name,
                    charter_summary: summarize_role_charter(&peer.charter),
                });
            }
        }

        Ok(Some(aionui_team::TeamRoleBrief {
            charter: role.charter,
            memory: role.memory,
            memory_dir: role.memory_dir,
            denied_tools: role.denied_tools,
            verifies: role.verifies,
            progress: role
                .progress
                .into_iter()
                .map(|progress| aionui_team::TeamRoleProgress {
                    task: progress.task,
                    state: progress.state,
                    updated_day: local_day(progress.updated_at),
                })
                .collect(),
            reported: role
                .reported
                .iter()
                .map(|report| {
                    format!(
                        "{} [{}] {}",
                        local_minute(report.at),
                        report.outcome.as_str(),
                        report.summary
                    )
                })
                .collect(),
            playbook,
            boss_profile,
            colleagues,
        }))
    }

    async fn remember(
        &self,
        assistant_id: &str,
        note: &str,
    ) -> Result<Option<aionui_team::TeamRoleMemoryNote>, String> {
        // Notes carry the day they were written, in the user's own time zone.
        let today = aionui_common::user_today();
        match self.service.remember(assistant_id, note, &today).await {
            Ok(noted) => Ok(Some(aionui_team::TeamRoleMemoryNote {
                line: noted.line,
                already_recorded: noted.already_recorded,
            })),
            Err(RoleError::InvalidId(_) | RoleError::NotFound(_)) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    async fn set_progress(
        &self,
        assistant_id: &str,
        task: &str,
        state: &str,
    ) -> Result<Option<aionui_team::TeamRoleProgressUpdate>, String> {
        match self.service.set_progress(assistant_id, task, state).await {
            Ok(update) => Ok(Some(aionui_team::TeamRoleProgressUpdate {
                task: update.task,
                closed: update.closed,
            })),
            Err(RoleError::InvalidId(_) | RoleError::NotFound(_)) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }
}

/// Adapts the team service to the scheduler's [`aionui_cron::executor::CronInboxPort`]:
/// a follow-up or a scheduled task that comes due in a team member's
/// conversation is put in that member's mailbox instead of being run as a turn
/// behind the team's back.
struct TeamInboxCronPort {
    team: Arc<aionui_team::TeamSessionService>,
}

#[async_trait::async_trait]
impl aionui_cron::executor::CronInboxPort for TeamInboxCronPort {
    async fn deliver(&self, user_id: &str, conversation_id: &str, content: &str) -> Result<bool, String> {
        self.team
            .deliver_follow_up(user_id, conversation_id, content)
            .await
            .map_err(|error| error.to_string())
    }
}

/// Adapts the role service to the scheduler's [`aionui_cron::executor::CronRolePort`]:
/// a scheduled task run as a resident role is told who it is, with the same
/// brief a team member gets, worded for a run that has no team around it; and
/// how each run ended is left in the role's thread when the run told the user
/// nothing itself.
struct RoleServiceCronPort {
    roles: RoleServiceTeamPort,
    conversations: Arc<dyn aionui_db::IConversationRepository>,
    broadcaster: Arc<dyn aionui_realtime::EventBroadcaster>,
}

#[async_trait::async_trait]
impl aionui_cron::executor::CronRolePort for RoleServiceCronPort {
    async fn standing_role(&self, assistant_id: &str) -> Option<String> {
        use aionui_team::TeamRolePort;

        match self.roles.role_brief(assistant_id).await {
            Ok(brief) => brief.map(|brief| aionui_team::prompts::render_scheduled_standing_role(&brief)),
            Err(error) => {
                // The run goes ahead without its role rather than not at all.
                tracing::warn!(assistant_id, error = %error, "cron: role brief unavailable");
                None
            }
        }
    }

    async fn asks_when_scheduled(&self, assistant_id: &str) -> bool {
        match self.roles.service.find(assistant_id).await {
            Ok(role) => role.is_some_and(|role| role.asks_when_scheduled),
            // An id that cannot name a role is an assistant that is not one.
            Err(RoleError::InvalidId(_)) => false,
            Err(error) => {
                // A role that cannot be read may be one that asks: the run asks
                // rather than acts unasked.
                tracing::warn!(assistant_id, error = %error, "cron: role unreadable, its run asks before it acts");
                true
            }
        }
    }

    async fn run_ended(&self, run: aionui_cron::executor::CronRunEnded) {
        use aionui_cron::executor::CronRunStatus;

        let roles = &self.roles.service;
        let thread = match roles.thread(&run.assistant_id).await {
            Ok(Some(thread)) => thread,
            Ok(None) | Err(RoleError::InvalidId(_) | RoleError::NotFound(_)) => return,
            Err(error) => {
                tracing::warn!(assistant_id = %run.assistant_id, error = %error, "cron: role thread unreadable, run not recorded");
                return;
            }
        };
        // A run in the thread itself is there to be read.
        if run.conversation_id.as_deref() == Some(thread.as_str()) {
            return;
        }
        let declaration = run
            .conversation_id
            .as_deref()
            .and_then(|conversation_id| roles.take_declaration(conversation_id));
        // What it told the user is in the thread already, as its report.
        if run.status == CronRunStatus::Ok && declaration.is_some_and(|declaration| declaration.reported) {
            return;
        }
        let at = aionui_common::now_ms();
        let content = serde_json::json!({
            "role_id": run.assistant_id,
            "job_id": run.job_id,
            "job_name": run.job_name,
            "status": run.status.as_str(),
            "outcome": declaration.map(|declaration| declaration.outcome.as_str()),
            "run_conversation_id": run.conversation_id,
            "scheduled_at": run.scheduled_at,
            "error": run.error,
            "at": at,
        });
        crate::router::runtime_role::leave_thread_card(
            self.conversations.as_ref(),
            self.broadcaster.as_ref(),
            &run.user_id,
            &thread,
            crate::router::runtime_role::ROLE_RUN_MESSAGE,
            content,
            at,
        )
        .await;
    }
}

/// Adapts the role service to the conversation service's
/// [`aionui_conversation::ConversationRolePort`]: a conversation the user starts
/// with a resident role opens with the role's charter and memory, worded for a
/// conversation the user takes part in.
struct RoleServiceConversationPort {
    roles: RoleServiceTeamPort,
    /// Where a role's recorded thread is looked up, to tell whether it still exists.
    conversations: Arc<dyn aionui_db::IConversationRepository>,
    cron: Option<Arc<aionui_cron::service::CronService>>,
}

#[async_trait::async_trait]
impl aionui_conversation::ConversationRolePort for RoleServiceConversationPort {
    async fn direct_role_section(&self, assistant_id: &str) -> Option<String> {
        use aionui_team::TeamRolePort;

        match self.roles.role_brief(assistant_id).await {
            Ok(brief) => brief.map(|brief| aionui_team::prompts::render_direct_standing_role(&brief)),
            Err(error) => {
                // The conversation opens without its role rather than not at all.
                tracing::warn!(assistant_id, error = %error, "conversation: role brief unavailable");
                None
            }
        }
    }

    async fn keeper_brief(
        &self,
        project_id: &str,
        opening: &str,
        assistant_id: Option<&str>,
    ) -> Option<aionui_conversation::ConversationKeeperBrief> {
        let brief = match self.roles.service.keeper_brief(project_id, opening, assistant_id).await {
            Ok(brief) => brief?,
            Err(error) => {
                // The conversation goes ahead unbriefed rather than not at all.
                tracing::warn!(project_id, error = %error, "conversation: keeper brief unavailable");
                return None;
            }
        };
        let day = brief
            .last_stop
            .as_ref()
            .map(|stop| local_day(stop.at))
            .unwrap_or_default();
        let card = match serde_json::to_value(&brief) {
            Ok(card) => card,
            Err(error) => {
                tracing::warn!(project_id, error = %error, "conversation: keeper brief not shown");
                return None;
            }
        };
        Some(aionui_conversation::ConversationKeeperBrief {
            role_id: brief.role_id.clone(),
            text: aionui_role::render_keeper_brief(&brief, "", &day),
            card,
        })
    }

    async fn keeper_debrief_context(
        &self,
        project_id: &str,
        assistant_id: Option<&str>,
        since: i64,
    ) -> Option<aionui_api_types::KeeperDebriefContext> {
        match self
            .roles
            .service
            .keeper_debrief_context(project_id, assistant_id, since)
            .await
        {
            Ok(context) => context,
            Err(error) => {
                tracing::warn!(project_id, error = %error, "conversation: keeper save context unavailable");
                None
            }
        }
    }

    async fn record_keeper_debrief(
        &self,
        input: aionui_conversation::KeeperDebriefInput<'_>,
    ) -> Option<aionui_api_types::KeeperDebrief> {
        let record = aionui_role::DebriefRecord {
            role_id: input.role_id,
            project_id: input.project_id,
            conversation_id: input.conversation_id,
            message_id: input.message_id,
            status: input.status,
            draft: input.draft,
            day: input.day,
            at: input.at,
        };
        match self.roles.service.record_debrief(record).await {
            Ok(debrief) => Some(debrief),
            Err(error) => {
                tracing::warn!(role_id = input.role_id, error = %error, "conversation: keeper save not recorded");
                None
            }
        }
    }

    async fn thread_news(&self, user_id: &str, assistant_id: &str, conversation_id: &str) -> Option<String> {
        let roles = &self.roles.service;
        let recorded = match roles.thread(assistant_id).await {
            Ok(recorded) => recorded,
            // An assistant id that cannot name a role directory is not a role.
            Err(RoleError::InvalidId(_)) => return None,
            Err(error) => {
                tracing::warn!(assistant_id, error = %error, "conversation: role thread unreadable");
                return None;
            }
        };
        let thread_gone = match recorded.as_deref() {
            Some(thread) if thread != conversation_id => {
                matches!(self.conversations.get(user_id, thread).await, Ok(None))
            }
            _ => false,
        };
        match roles
            .open_thread_turn(assistant_id, conversation_id, thread_gone, aionui_common::now_ms())
            .await
        {
            Ok(aionui_role::ThreadTurn::Thread { reports, adopted }) => {
                if adopted {
                    tracing::info!(
                        assistant_id,
                        conversation_id,
                        "role takes this conversation as its thread"
                    );
                }
                let lines: Vec<String> = reports
                    .iter()
                    .map(|report| {
                        format!(
                            "{} [{}] {}",
                            local_minute(report.at),
                            report.outcome.as_str(),
                            report.summary
                        )
                    })
                    .collect();
                aionui_team::prompts::render_thread_news(&lines)
            }
            Ok(aionui_role::ThreadTurn::Aside) => None,
            // Not a role: its conversations have no thread.
            Err(RoleError::NotFound(_) | RoleError::InvalidId(_)) => None,
            Err(error) => {
                tracing::warn!(assistant_id, error = %error, "conversation: role thread not opened");
                None
            }
        }
    }

    async fn thread_state(
        &self,
        assistant_id: &str,
        conversation_id: &str,
    ) -> Option<aionui_conversation::RoleThreadState> {
        match self.roles.service.thread_upkeep(assistant_id, conversation_id).await {
            Ok(upkeep) => upkeep.map(|upkeep| aionui_conversation::RoleThreadState {
                summarized_to: upkeep.summarized_to.map(|mark| aionui_conversation::RoleThreadMark {
                    created_at: mark.created_at,
                    id: mark.id,
                }),
                rotated_at: upkeep.rotated_at,
                leaves: upkeep.leaves,
            }),
            // Not a role, or an id no role directory could carry.
            Err(RoleError::InvalidId(_) | RoleError::NotFound(_)) => None,
            Err(error) => {
                tracing::warn!(assistant_id, error = %error, "conversation: role thread summaries unreadable");
                None
            }
        }
    }

    async fn add_thread_leaf(
        &self,
        assistant_id: &str,
        conversation_id: &str,
        leaf: &str,
        through: aionui_conversation::RoleThreadMark,
    ) -> bool {
        let through = aionui_role::ThreadMark {
            created_at: through.created_at,
            id: through.id,
        };
        match self
            .roles
            .service
            .add_thread_leaf(assistant_id, conversation_id, leaf, through)
            .await
        {
            Ok(kept) => kept,
            Err(error) => {
                tracing::warn!(assistant_id, error = %error, "conversation: role thread summary not kept");
                false
            }
        }
    }

    async fn mark_thread_rotated(&self, assistant_id: &str, conversation_id: &str, at: i64) {
        if let Err(error) = self
            .roles
            .service
            .mark_thread_rotated(assistant_id, conversation_id, at)
            .await
        {
            tracing::warn!(assistant_id, error = %error, "conversation: role thread move not noted");
        }
    }

    async fn catch_up_recall(&self, user_id: &str, assistant_id: &str) {
        crate::router::runtime_role::catch_up_role_recall(
            user_id,
            assistant_id,
            &self.roles.service,
            self.conversations.as_ref(),
        )
        .await;
    }

    async fn retrospective_context(
        &self,
        user_id: &str,
        assistant_id: &str,
    ) -> Option<aionui_conversation::RoleRetrospectiveContext> {
        let role = self.roles.service.find(assistant_id).await.ok()??;
        let (last_retrospective_at, _) = self.roles.service.dreamer_timestamps(assistant_id).await.ok()?;
        let playbook_lines = self
            .roles
            .service
            .prompt_playbook(assistant_id)
            .await
            .unwrap_or_default();
        let boss_profile = self.roles.service.boss_profile().await.unwrap_or_default();
        let mut failed_runs = Vec::new();
        if let Some(ref cron) = self.cron
            && let Ok(jobs) = cron
                .list_jobs(user_id, &aionui_api_types::ListCronJobsQuery { conversation_id: None })
                .await
        {
            for job in jobs {
                let matches_role = job
                    .agent_config
                    .as_ref()
                    .and_then(|c| c.assistant_id.as_deref().or(c.custom_agent_id.as_deref()))
                    == Some(assistant_id);
                if matches_role && job.last_status == Some(aionui_cron::types::JobStatus::Error) {
                    let err = job.last_error.unwrap_or_default();
                    failed_runs.push(format!("- {}: {}", job.name, err));
                }
            }
        }
        let progress = role
            .progress
            .iter()
            .map(|task| {
                let state: String = task.state.split_whitespace().collect::<Vec<_>>().join(" ");
                let state: String = state.chars().take(RETROSPECTIVE_TASK_CHARS).collect();
                format!("- {} ({}): {state}", task.task, local_day(task.updated_at))
            })
            .collect();
        let reports = role
            .reported
            .iter()
            .rev()
            .map(|report| {
                let line = format!(
                    "{} [{}] {}",
                    local_minute(report.at),
                    report.outcome.as_str(),
                    report.summary
                );
                (report.at, line)
            })
            .collect();
        Some(aionui_conversation::RoleRetrospectiveContext {
            last_retrospective_at,
            playbook_lines,
            boss_profile,
            failed_runs,
            memory: role.memory,
            progress,
            reports,
        })
    }

    async fn apply_retrospective(
        &self,
        assistant_id: &str,
        playbook_ops: &[aionui_api_types::PlaybookDeltaOp],
        boss_ops: &[aionui_api_types::PlaybookDeltaOp],
        actor: &str,
        reason: &str,
        now: i64,
    ) {
        if let Err(error) = self
            .roles
            .service
            .apply_retrospective(assistant_id, playbook_ops, boss_ops, actor, reason, now)
            .await
        {
            tracing::warn!(assistant_id, error = %error, "conversation: role retrospective not applied");
        }
    }

    async fn role_phrases(&self, assistant_id: &str) -> Option<aionui_api_types::RolePhrasesResponse> {
        self.roles.service.phrases(assistant_id).await.ok()
    }

    async fn save_role_phrases(&self, assistant_id: &str, phrases: &aionui_api_types::RolePhrasesResponse) -> bool {
        match self.roles.service.save_phrases(assistant_id, phrases).await {
            Ok(()) => true,
            Err(error) => {
                tracing::warn!(assistant_id, error = %error, "conversation: role phrases not saved");
                false
            }
        }
    }

    async fn next_uncondensed_leaf_batch(
        &self,
        assistant_id: &str,
        batch_size: usize,
    ) -> Option<(String, usize, Vec<String>)> {
        self.roles
            .service
            .next_uncondensed_leaf_batch(assistant_id, batch_size)
            .await
            .ok()
            .flatten()
    }

    async fn record_condensed_leaf(
        &self,
        assistant_id: &str,
        conversation_id: &str,
        expected_start: usize,
        consumed_count: usize,
        condensed_leaf: &str,
    ) -> bool {
        self.roles
            .service
            .record_condensed_leaf(
                assistant_id,
                conversation_id,
                expected_start,
                consumed_count,
                condensed_leaf,
            )
            .await
            .unwrap_or(false)
    }

    async fn is_resident_role(&self, assistant_id: &str) -> bool {
        matches!(self.roles.service.find(assistant_id).await, Ok(Some(_)))
    }

    async fn role_thread(&self, assistant_id: &str) -> Result<Option<String>, String> {
        match self.roles.service.thread(assistant_id).await {
            Ok(thread) => Ok(thread),
            Err(RoleError::InvalidId(_) | RoleError::NotFound(_)) => Ok(None),
            Err(error) => Err(error.to_string()),
        }
    }

    async fn claim_role_thread(
        &self,
        assistant_id: &str,
        conversation_id: &str,
        thread_gone: bool,
        now: i64,
    ) -> Result<(), String> {
        self.roles
            .service
            .open_thread_turn(assistant_id, conversation_id, thread_gone, now)
            .await
            .map(|_| ())
            .map_err(|error| error.to_string())
    }

    async fn is_role_send_allowed(&self, assistant_id: &str) -> bool {
        match self.roles.service.find(assistant_id).await {
            Ok(Some(role)) => !role
                .denied_tools
                .iter()
                .any(|tool| tool == aionui_api_types::ROLE_SEND_TOOL_NAME),
            _ => true,
        }
    }

    async fn asks_when_scheduled(&self, assistant_id: &str) -> bool {
        match self.roles.service.find(assistant_id).await {
            Ok(Some(role)) => role.asks_when_scheduled,
            _ => true,
        }
    }
}

struct RoleGovernanceAdapter {
    roles: Arc<RoleService>,
    cron: Arc<aionui_cron::service::CronService>,
    conversation: ConversationService,
    conversations: Arc<dyn aionui_db::IConversationRepository>,
    task_manager: Arc<dyn IWorkerTaskManager>,
}

impl RoleGovernanceAdapter {
    async fn run_dreamer_pass(
        &self,
        user_id: &str,
        role_id: &str,
        force_retrospective: bool,
    ) -> Result<aionui_api_types::RoleDreamResponse, String> {
        // One memory pass of the role at a time: the keeper's automatic saves
        // and the thread's summaries wait while the dreamer runs.
        let _pass = aionui_conversation::lock_role_pass(role_id).await;
        let role = self.roles.get(role_id).await.map_err(|e| e.to_string())?;
        let now = aionui_common::now_ms();
        let today = aionui_common::user_today();
        let (decayed_playbook, archived_progress) = self
            .roles
            .run_zero_llm_decay(role_id, &today, now)
            .await
            .map_err(|e| e.to_string())?;

        let llm_outcome = self
            .conversation
            .run_role_dreamer_tasks(
                user_id,
                role_id,
                role.thread_conversation_id.as_deref(),
                &role.memory,
                force_retrospective,
                &self.task_manager,
            )
            .await;

        let mut curated_memory = false;
        let mut error = llm_outcome.error;
        if let Some(tidied) = llm_outcome.curated_memory {
            let stamp = aionui_common::user_now().format("%Y-%m-%d-%H%M%S").to_string();
            // Only over the memory the dreamer read: a note the user took
            // back meanwhile is not brought back by the tidied copy.
            match self
                .roles
                .curate_memory_from(
                    role_id,
                    &role.memory,
                    &tidied,
                    &stamp,
                    "dreamer",
                    "dreamer: verified and curated memory",
                )
                .await
            {
                Ok(Some(done)) => curated_memory = done.archived_as.is_some(),
                Ok(None) => {
                    tracing::info!(
                        role_id,
                        "role dreamer: notes changed during the pass; the tidied copy is dropped"
                    );
                }
                Err(curate_error) => {
                    tracing::warn!(role_id, error = %curate_error, "role dreamer: tidied notes not saved");
                    let reason = format!("curate: {curate_error}");
                    error = Some(match error {
                        Some(earlier) => format!("{earlier}; {reason}"),
                        None => reason,
                    });
                }
            }
        }

        let _ = self
            .roles
            .mark_dreamer_ran(role_id, aionui_common::now_ms(), error.as_deref())
            .await;
        Ok(aionui_api_types::RoleDreamResponse {
            decayed_playbook,
            archived_progress,
            curated_memory,
            retrospective_ran: llm_outcome.retrospective_ran,
            condensed_batches: llm_outcome.condensed_batches,
            error,
        })
    }
}

#[async_trait::async_trait]
impl aionui_role::RoleExternalPort for RoleGovernanceAdapter {
    async fn apply_cron_proposal(
        &self,
        user_id: &str,
        _role_id: &str,
        change: &aionui_api_types::RoleProposalChange,
    ) -> Result<(), String> {
        match change {
            aionui_api_types::RoleProposalChange::CreateCronJob { payload, .. } => {
                if let Some(conv_id) = payload.get("conversation_helper").and_then(serde_json::Value::as_str)
                    && let Some(inner) = payload.get("request")
                {
                    let req: aionui_api_types::CreateConversationCronRequest =
                        serde_json::from_value(inner.clone()).map_err(|e| e.to_string())?;
                    self.cron
                        .create_for_conversation_helper(user_id, conv_id, req)
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                } else {
                    let req: aionui_api_types::CreateCronJobRequest =
                        serde_json::from_value(payload.clone()).map_err(|e| e.to_string())?;
                    self.cron
                        .add_job(user_id, req)
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                }
            }
            aionui_api_types::RoleProposalChange::UpdateCronJob { job_id, payload, .. } => {
                if let Some(conv_id) = payload.get("conversation_helper").and_then(serde_json::Value::as_str)
                    && let Some(inner) = payload.get("request")
                {
                    let req: aionui_api_types::UpdateConversationCronRequest =
                        serde_json::from_value(inner.clone()).map_err(|e| e.to_string())?;
                    self.cron
                        .update_for_conversation_helper(user_id, conv_id, job_id, req)
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                } else {
                    let req: aionui_api_types::UpdateCronJobRequest =
                        serde_json::from_value(payload.clone()).map_err(|e| e.to_string())?;
                    self.cron
                        .update_job(user_id, job_id, req)
                        .await
                        .map(|_| ())
                        .map_err(|e| e.to_string())
                }
            }
            aionui_api_types::RoleProposalChange::DeleteCronJob { job_id, .. } => {
                self.cron.remove_job(user_id, job_id).await.map_err(|e| e.to_string())
            }
            aionui_api_types::RoleProposalChange::UpdateRole { .. } => Ok(()),
        }
    }

    async fn on_debrief_changed(&self, user_id: &str, debrief: &aionui_api_types::KeeperDebrief) {
        self.conversation.refresh_keeper_debrief_card(user_id, debrief).await;
    }

    async fn on_role_dismissed(&self, user_id: &str, role_id: &str) {
        let Ok(jobs) = self
            .cron
            .list_jobs(user_id, &aionui_api_types::ListCronJobsQuery { conversation_id: None })
            .await
        else {
            return;
        };
        for job in jobs {
            let direct_match = job
                .agent_config
                .as_ref()
                .and_then(|c| c.assistant_id.as_deref().or(c.custom_agent_id.as_deref()))
                == Some(role_id);
            let conv_match = if !direct_match && !job.conversation_id.trim().is_empty() {
                self.conversations
                    .get_assistant_snapshot(user_id, &job.conversation_id)
                    .await
                    .ok()
                    .flatten()
                    .is_some_and(|snap| snap.assistant_id == role_id)
            } else {
                false
            };
            if !direct_match && !conv_match {
                continue;
            }
            if aionui_cron::follow_up::is_follow_up(&job) {
                let _ = self.cron.remove_job(user_id, &job.id).await;
            } else if job.enabled {
                let pause = aionui_api_types::UpdateCronJobRequest {
                    name: None,
                    description: None,
                    enabled: Some(false),
                    schedule: None,
                    message: None,
                    execution_mode: None,
                    agent_config: None,
                    conversation_title: None,
                    max_retries: None,
                    queue_enabled: None,
                };
                if let Err(error) = self.cron.update_job(user_id, &job.id, pause).await {
                    tracing::warn!(role_id, job_id = %job.id, error = %error, "role dismiss: failed to pause cron job");
                }
            }
        }
    }

    async fn run_dreamer(&self, user_id: &str, role_id: &str) -> Result<aionui_api_types::RoleDreamResponse, String> {
        self.run_dreamer_pass(user_id, role_id, true).await
    }
}

#[async_trait::async_trait]
impl aionui_cron::CronRoleProposalPort for RoleGovernanceAdapter {
    async fn is_resident_role(&self, assistant_id: &str) -> bool {
        matches!(self.roles.find(assistant_id).await, Ok(Some(_)))
    }

    async fn conversation_assistant_id(&self, user_id: &str, conversation_id: &str) -> Option<String> {
        self.conversations
            .get_assistant_snapshot(user_id, conversation_id)
            .await
            .ok()
            .flatten()
            .map(|snap| snap.assistant_id)
    }

    async fn stage_cron_proposal(
        &self,
        role_id: &str,
        summary: String,
        detail: String,
        from_conversation_id: Option<String>,
        change: aionui_api_types::RoleProposalChange,
    ) -> Result<aionui_api_types::RoleProposal, String> {
        self.roles
            .stage_proposal(
                role_id,
                summary,
                detail,
                from_conversation_id,
                change,
                aionui_common::now_ms(),
            )
            .await
            .map_err(|e| e.to_string())
    }
}

#[async_trait::async_trait]
impl aionui_assistant::AssistantRuntimeSyncPort for RoleGovernanceAdapter {
    async fn on_assistant_runtime_updated(&self, user_id: &str, assistant_id: &str) -> Result<(), String> {
        let mut errors = Vec::new();
        if let Err(error) = self
            .conversation
            .sync_role_thread_runtime(user_id, assistant_id, false, &self.task_manager)
            .await
        {
            errors.push(format!("role thread sync failed: {error}"));
        }
        if let Err(error) = self.cron.sync_jobs_for_assistant_runtime(user_id, assistant_id).await {
            errors.push(format!("cron runtime sync failed: {error}"));
        }
        if errors.is_empty() {
            Ok(())
        } else {
            Err(errors.join("; "))
        }
    }

    async fn on_assistant_identity_updated(&self, user_id: &str, assistant_id: &str) -> Result<(), String> {
        self.conversation
            .sync_role_thread_identity(user_id, assistant_id)
            .await
            .map(|_| ())
            .map_err(|error| format!("role thread identity sync failed: {error}"))
    }
}

async fn reconcile_drifted_role_threads(adapter: &RoleGovernanceAdapter) {
    let Ok(roles) = adapter.roles.list().await else {
        return;
    };
    for role in roles {
        let owner_user_id = match role.thread_conversation_id.as_deref() {
            Some(thread_id) => adapter
                .conversations
                .owner_user_id(thread_id)
                .await
                .ok()
                .flatten()
                .unwrap_or_else(|| "system_default_user".to_owned()),
            None => "system_default_user".to_owned(),
        };
        if let Err(error) = adapter
            .conversation
            .sync_role_thread_runtime(&owner_user_id, &role.id, true, &adapter.task_manager)
            .await
        {
            tracing::warn!(
                role_id = %role.id,
                error = %error,
                "startup: failed to reconcile drifted resident role thread"
            );
        }
        if let Err(error) = adapter
            .cron
            .sync_jobs_for_assistant_runtime(&owner_user_id, &role.id)
            .await
        {
            tracing::warn!(
                role_id = %role.id,
                error = %error,
                "startup: failed to reconcile resident role cron jobs"
            );
        }
    }
}

/// Go over every resident role while the user is away: every half hour, a
/// role whose pass is due (see [`aionui_conversation::dreamer_due`]) gets one.
/// "Away" is read from what the user does, not from the machine's clock, so
/// it follows the user's own night wherever the machine keeps its time.
fn spawn_role_dreamer_loop(adapter: Arc<RoleGovernanceAdapter>) {
    // Starting the backend is the user's doing: quiet time counts from here.
    aionui_common::note_user_activity();
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(30 * 60));
        // Skip the immediate startup tick so boot stays instant.
        interval.tick().await;
        loop {
            interval.tick().await;
            let Ok(roles) = adapter.roles.list().await else {
                continue;
            };
            for role in roles {
                let now = aionui_common::now_ms();
                let near_memory_cap = role.memory.len() >= aionui_conversation::DREAMER_CURATE_THRESHOLD_BYTES;
                if !aionui_conversation::dreamer_due(
                    now,
                    role.dreamer.last_dreamer_at,
                    role.dreamer.last_error.is_some(),
                    aionui_common::user_quiet_for(now),
                    near_memory_cap,
                ) {
                    continue;
                }
                if let Err(error) = adapter.run_dreamer_pass("system_default_user", &role.id, false).await {
                    tracing::warn!(role_id = %role.id, error = %error, "role dreamer: background pass failed");
                }
            }
        }
    });
}

/// Keep a role's quick phrases up with the user between its daily passes:
/// every ten minutes, a role whose thread has piled up new short messages
/// while the user is quiet gets them drawn again (see
/// [`aionui_conversation::ConversationService::draw_role_phrases_early`]).
/// A draw that failed waits an hour before the next try.
fn spawn_role_phrase_loop(adapter: Arc<RoleGovernanceAdapter>) {
    const FAILED_RETRY_MS: i64 = 60 * 60 * 1_000;
    tokio::spawn(async move {
        let mut interval = tokio::time::interval(std::time::Duration::from_secs(10 * 60));
        // Skip the immediate startup tick so boot stays instant.
        interval.tick().await;
        let mut failed_at: std::collections::HashMap<String, i64> = std::collections::HashMap::new();
        loop {
            interval.tick().await;
            let Ok(roles) = adapter.roles.list().await else {
                continue;
            };
            for role in roles {
                let Some(thread_id) = role.thread_conversation_id.as_deref() else {
                    continue;
                };
                let now = aionui_common::now_ms();
                if failed_at
                    .get(&role.id)
                    .is_some_and(|at| now.saturating_sub(*at) < FAILED_RETRY_MS)
                {
                    continue;
                }
                let drawn = adapter
                    .conversation
                    .draw_role_phrases_early(
                        "system_default_user",
                        &role.id,
                        thread_id,
                        aionui_common::user_quiet_for(now),
                        &adapter.task_manager,
                    )
                    .await;
                if let Err(error) = drawn {
                    tracing::warn!(role_id = %role.id, error = %error, "role phrases: early draw failed");
                    failed_at.insert(role.id.clone(), now);
                }
            }
        }
    });
}

/// How much of an open task's state a retrospective reads.
const RETROSPECTIVE_TASK_CHARS: usize = 300;

/// The minute of a millisecond timestamp in the user's own time zone
/// (`YYYY-MM-DD HH:MM`), empty for a timestamp that names no moment.
fn local_minute(timestamp_ms: i64) -> String {
    aionui_common::user_minute(timestamp_ms)
}

/// The day of a millisecond timestamp in the user's own time zone
/// (`YYYY-MM-DD`), empty for a timestamp that names no moment.
fn local_day(timestamp_ms: i64) -> String {
    aionui_common::user_day(timestamp_ms)
}

/// Adapts the concrete conversation / team / project services to the sidebar's
/// [`aionui_sidebar::RemoveProjectPorts`] trait so `remove_project` (BR-19) can
/// reuse the existing per-unit delete paths (`ConversationService::delete`,
/// `TeamSessionService::remove_team`, `ProjectService::delete_project`) without
/// the sidebar crate depending on any of them.
struct RemoveProjectAdapter {
    conversation: ConversationService,
    team: Arc<TeamSessionService>,
    project: ProjectService,
}

#[async_trait::async_trait]
impl aionui_sidebar::RemoveProjectPorts for RemoveProjectAdapter {
    async fn delete_conversation(&self, user_id: &str, conversation_id: &str) -> Result<(), String> {
        self.conversation
            .delete(user_id, conversation_id)
            .await
            .map_err(|err| err.to_string())
    }

    async fn remove_team(&self, user_id: &str, team_id: &str) -> Result<(), String> {
        self.team
            .remove_team(user_id, team_id)
            .await
            .map_err(|err| err.to_string())
    }

    async fn delete_project_record(&self, user_id: &str, project_id: &str) -> Result<(), String> {
        self.project
            .delete_project(user_id, project_id)
            .await
            .map_err(|err| err.to_string())
    }
}

/// Adapts the process-teardown paths to the sidebar's
/// [`aionui_sidebar::ArchiveTeardownPorts`] trait so the archive flip can
/// release the agent runtime the same way delete does — kill the conversation's
/// agent process, tear down the team runtime — without deleting any data and
/// without the sidebar crate depending on the ai-agent / team crates.
struct ArchiveTeardownAdapter {
    task_manager: Arc<dyn IWorkerTaskManager>,
    team: Arc<TeamSessionService>,
}

#[async_trait::async_trait]
impl ArchiveTeardownPorts for ArchiveTeardownAdapter {
    async fn stop_conversation(&self, _user_id: &str, conversation_id: &str) -> Result<(), String> {
        // Ownership was already verified by the owner-scoped archive flip; this
        // is a pure process kill (no DB write). `kill_and_wait` is a no-op for a
        // conversation with no live runtime, so an already-idle agent is fine.
        self.task_manager
            .kill_and_wait(conversation_id, Some(AgentKillReason::Archived))
            .await;
        Ok(())
    }

    async fn stop_team(&self, user_id: &str, team_id: &str) -> Result<(), String> {
        self.team
            .stop_team_processes(user_id, team_id)
            .await
            .map_err(|err| err.to_string())
    }
}

/// Build the default `McpRouterState` from application services.
pub fn build_mcp_state(services: &AppServices) -> McpRouterState {
    let pool = services.database.pool().clone();
    let repo: Arc<dyn aionui_db::IMcpServerRepository> = Arc::new(aionui_db::SqliteMcpServerRepository::new(pool));

    let adapters: Vec<Arc<dyn McpAgentAdapter>> = vec![
        Arc::new(ClaudeAdapter),
        Arc::new(GeminiAdapter),
        Arc::new(QwenAdapter),
        Arc::new(CodexAdapter),
        Arc::new(CodeBuddyAdapter),
        Arc::new(OpencodeAdapter),
        Arc::new(AionrsAdapter),
        Arc::new(AionuiAdapter::new(repo.clone())),
    ];

    let oauth_token_repo: Arc<dyn aionui_db::IOAuthTokenRepository> = Arc::new(
        aionui_db::SqliteOAuthTokenRepository::new(services.database.pool().clone()),
    );
    let http_client = reqwest::Client::new();

    McpRouterState {
        config_service: McpConfigService::new(repo.clone()),
        sync_service: McpSyncService::new(repo, adapters),
        connection_test_service: McpConnectionTestService::new(http_client.clone(), services.event_bus.clone()),
        oauth_service: aionui_mcp::McpOAuthService::new(oauth_token_repo, http_client),
    }
}

/// Adapter exposing the assistant service's lazy generated-assistant
/// materialization to the channel settings service (avoids a channel→assistant
/// crate dependency; the binding happens here in the composition layer).
struct GeneratedAssistantMaterializerAdapter {
    assistant: Arc<aionui_assistant::AssistantService>,
}

#[async_trait::async_trait]
impl aionui_channel::channel_settings::ChannelGeneratedAssistantMaterializer for GeneratedAssistantMaterializerAdapter {
    async fn ensure_generated_assistants(&self, user_id: &str) {
        // list_for_user runs the per-user generated reconcile as a side effect.
        if let Err(error) = self.assistant.list_for_user(user_id).await {
            tracing::warn!(user_id, error = %error, "channel default: generated assistant materialization failed");
        }
    }
}

fn build_channel_settings_service(
    services: &AppServices,
    generated_assistant_materializer: Option<
        Arc<dyn aionui_channel::channel_settings::ChannelGeneratedAssistantMaterializer>,
    >,
) -> Arc<aionui_channel::channel_settings::ChannelSettingsService> {
    let pref_repo: Arc<dyn aionui_db::IClientPreferenceRepository> =
        Arc::new(SqliteClientPreferenceRepository::new(services.database.pool().clone()));

    let mut service = aionui_channel::channel_settings::ChannelSettingsService::new(pref_repo)
        .with_agent_metadata_repo(Arc::new(SqliteAgentMetadataRepository::new(
            services.database.pool().clone(),
        )))
        .with_assistant_repos(
            Arc::new(SqliteAssistantDefinitionRepository::new(
                services.database.pool().clone(),
            )),
            Arc::new(SqliteAssistantOverlayRepository::new(services.database.pool().clone())),
        );
    if let Some(materializer) = generated_assistant_materializer {
        service = service.with_generated_assistant_materializer(materializer);
    }
    Arc::new(service)
}

async fn build_channel_message_service(
    services: &AppServices,
    channel_settings: Arc<aionui_channel::channel_settings::ChannelSettingsService>,
) -> Arc<aionui_channel::message_service::ChannelMessageService> {
    Arc::new(aionui_channel::message_service::ChannelMessageService::new(
        Arc::new(services.conversation_service.clone()),
        services.worker_task_manager.clone(),
        channel_settings,
    ))
}

async fn startup_channel_owner_user_id(services: &AppServices) -> Option<String> {
    if services.identity_mode == IdentityMode::AionPro {
        return None;
    }

    let owner_user_id = services
        .user_repo
        .get_primary_webui_user()
        .await
        .ok()
        .flatten()
        .map(|u| u.id)
        .unwrap_or_else(|| "system_default_user".to_string());
    Some(owner_user_id)
}

/// Build the default `ChannelRouterState` and orchestrator components.
pub async fn build_channel_state(
    services: &AppServices,
    extension_registry: ExtensionRegistry,
    generated_assistant_materializer: Option<
        Arc<dyn aionui_channel::channel_settings::ChannelGeneratedAssistantMaterializer>,
    >,
) -> (ChannelRouterState, ChannelOrchestratorComponents) {
    let pool = services.database.pool().clone();
    let repo: Arc<dyn aionui_db::IChannelRepository> = Arc::new(aionui_db::SqliteChannelRepository::new(pool));
    let encryption_key = derive_encryption_key(&services.encryption_secret_raw);

    let (message_tx, message_rx) = tokio::sync::mpsc::channel(256);
    let (confirm_tx, confirm_rx) = tokio::sync::mpsc::channel(256);

    let manager = Arc::new(aionui_channel::manager::ChannelManager::new(
        repo.clone(),
        services.event_bus.clone(),
        encryption_key,
        message_tx,
        confirm_tx,
    ));

    let pairing_service = Arc::new(aionui_channel::pairing::PairingService::new(
        repo.clone(),
        services.event_bus.clone(),
    ));

    let session_manager = Arc::new(aionui_channel::session::SessionManager::new(repo.clone()));

    let plugin_factory: Arc<aionui_channel::manager::PluginFactory> =
        Arc::new(Box::new(aionui_channel::plugins::create_plugin));

    // Build channel settings service for per-plugin agent/model configuration.
    let channel_settings = build_channel_settings_service(services, generated_assistant_materializer);
    let startup_owner_user_id = startup_channel_owner_user_id(services).await;

    // Build orchestrator dependencies
    let action_executor = Arc::new(aionui_channel::action::ActionExecutor::new(
        Arc::clone(&pairing_service),
        Arc::clone(&session_manager),
        Arc::clone(&channel_settings),
        startup_owner_user_id.clone(),
    ));

    let message_service = build_channel_message_service(services, Arc::clone(&channel_settings)).await;

    let orchestrator = aionui_channel::orchestrator::ChannelOrchestrator::new(
        action_executor,
        message_service,
        Arc::clone(&session_manager),
        manager.clone() as Arc<dyn aionui_channel::stream_relay::ChannelSender>,
    );

    let state = ChannelRouterState {
        manager: Arc::clone(&manager),
        pairing_service,
        session_manager,
        repo,
        plugin_factory: Arc::clone(&plugin_factory),
        settings_service: channel_settings,
        extension_registry,
    };

    let components = ChannelOrchestratorComponents {
        orchestrator,
        message_rx,
        confirm_rx,
        manager,
        plugin_factory,
        owner_user_id: startup_owner_user_id,
    };

    (state, components)
}

/// Backlog of assistant MCP binding changes held between the event bus and the
/// team service. Bounded on purpose: the payload is tiny and a deep queue would
/// only delay work that a single trailing reconcile subsumes anyway.
const ASSISTANT_MCP_EVENT_QUEUE_SIZE: usize = 64;

/// Bridge `assistant.mcpBindingChanged` from the shared event bus into the team
/// service.
///
/// Two tasks rather than one on purpose. The receive loop must stay cheap: the
/// bus is shared with every streaming WebSocket event and has a bounded backlog,
/// so a slow consumer is dropped (`Lagged`) rather than waited for. Applying a
/// binding change is NOT cheap — it re-resolves MCP against the database and can
/// restart a runtime — so it runs on a separate worker and the receive loop only
/// forwards. A `Lagged` gap means binding events were silently discarded, which
/// would leave members on a stale MCP set; it is repaired by asking for a full
/// reconcile instead of being ignored.
fn spawn_assistant_mcp_binding_watcher(
    mut event_rx: tokio::sync::broadcast::Receiver<aionui_api_types::WebSocketMessage<serde_json::Value>>,
    service: Arc<TeamSessionService>,
) {
    enum McpBindingWork {
        Changed(aionui_api_types::AssistantMcpBindingChanged),
        ReconcileAll,
    }

    let (work_tx, mut work_rx) = tokio::sync::mpsc::channel::<McpBindingWork>(ASSISTANT_MCP_EVENT_QUEUE_SIZE);

    tokio::spawn(async move {
        while let Some(work) = work_rx.recv().await {
            match work {
                McpBindingWork::Changed(payload) => service.handle_assistant_mcp_binding_changed(payload).await,
                McpBindingWork::ReconcileAll => service.reconcile_all_assistant_mcp_bindings().await,
            }
        }
    });

    tokio::spawn(async move {
        loop {
            let work = match event_rx.recv().await {
                Ok(event) if event.name == aionui_api_types::ASSISTANT_MCP_BINDING_CHANGED_EVENT => {
                    match serde_json::from_value::<aionui_api_types::AssistantMcpBindingChanged>(event.data) {
                        Ok(payload) => McpBindingWork::Changed(payload),
                        Err(error) => {
                            tracing::warn!(error = %error, "invalid assistant MCP binding event");
                            continue;
                        }
                    }
                }
                Ok(_) => continue,
                Err(tokio::sync::broadcast::error::RecvError::Lagged(skipped)) => {
                    tracing::warn!(
                        skipped,
                        "assistant MCP binding watcher lagged; reconciling every active session"
                    );
                    McpBindingWork::ReconcileAll
                }
                Err(tokio::sync::broadcast::error::RecvError::Closed) => break,
            };
            // A full queue means the worker is already behind on the same kind of
            // work; a trailing reconcile will cover whatever we drop here, so
            // degrade to that rather than blocking the bus receiver.
            if work_tx.try_send(work).is_err() {
                tracing::warn!("assistant MCP binding queue is full; requesting a full reconcile");
                if work_tx.send(McpBindingWork::ReconcileAll).await.is_err() {
                    break;
                }
            }
        }
    });
}

/// Build the default `TeamRouterState` from application services.
///
/// `backend_binary_path` is resolved once while constructing `AppServices` and
/// cloned into each builder that needs it, per
/// `docs/teams/phase1/interface-contracts.md` §10.
pub fn build_team_state(
    services: &AppServices,
    _cron_service: Option<Arc<aionui_cron::service::CronService>>,
    backend_binary_path: Arc<std::path::PathBuf>,
    assistant_service: Arc<AssistantService>,
) -> TeamRouterState {
    #[derive(Clone)]
    struct AssistantServiceTeamCatalog {
        assistant_service: Arc<AssistantService>,
    }

    #[async_trait::async_trait]
    impl TeamAssistantCatalogPort for AssistantServiceTeamCatalog {
        async fn list_team_selectable_assistants(
            &self,
            user_id: &str,
        ) -> Result<Vec<TeamAssistantCatalogEntry>, aionui_team::TeamError> {
            let assistants = self.assistant_service.list_for_user(user_id).await.map_err(|error| {
                aionui_team::TeamError::InvalidRequest(format!("assistant catalog unavailable: {error}"))
            })?;

            Ok(assistants
                .into_iter()
                .filter(|assistant| assistant.team_selectable)
                .filter_map(|assistant| {
                    let agent = assistant.agent?;
                    let backend = agent
                        .acp_backend
                        .unwrap_or_else(|| agent.r#type.serde_name().to_owned());
                    Some(TeamAssistantCatalogEntry {
                        assistant_id: assistant.id,
                        name: assistant.name,
                        backend,
                        description: assistant.description.unwrap_or_default(),
                        skills: assistant
                            .enabled_skills
                            .into_iter()
                            .chain(assistant.custom_skill_names)
                            .collect(),
                    })
                })
                .collect())
        }
    }

    let pool = services.database.pool().clone();
    let team_repo: Arc<dyn aionui_db::ITeamRepository> = Arc::new(aionui_db::SqliteTeamRepository::new(pool.clone()));
    let conv_service = services.conversation_service.clone();
    let conv_repo: Arc<dyn IConversationRepository> = Arc::new(SqliteConversationRepository::new(pool));
    let adapters = Arc::new(TeamConversationAdapters::new(
        conv_service,
        conv_repo,
        Arc::new(SqliteAgentMetadataRepository::new(services.database.pool().clone())),
        services.worker_task_manager.clone(),
    ));
    let conversation_port: Arc<dyn TeamConversationProvisioningPort> = adapters.clone();
    let projection_store: Arc<dyn TeamProjectionMessageStore> = adapters.clone();
    let turn_port: Arc<dyn AgentTurnExecutionPort> = adapters.clone();
    let slash_command_port: Arc<dyn NativeSlashCommandPort> = adapters.clone();
    let cancellation_port: Arc<dyn AgentTurnCancellationPort> = adapters;
    let capability_port: Arc<dyn aionui_team::TeamToolCapabilityPort> = Arc::new(TeamCapabilityResolver::new(
        Arc::new(SqliteAgentMetadataRepository::new(services.database.pool().clone())),
    ));
    let service = TeamSessionService::new_with_prompt_dump(
        team_repo,
        Arc::new(SqliteAgentMetadataRepository::new(services.database.pool().clone())),
        Arc::new(AssistantServiceTeamCatalog { assistant_service }),
        Arc::new(SqliteAssistantDefinitionRepository::new(
            services.database.pool().clone(),
        )),
        Arc::new(SqliteAssistantOverlayRepository::new(services.database.pool().clone())),
        Arc::new(SqliteProviderRepository::new(services.database.pool().clone())),
        conversation_port,
        projection_store,
        services.event_bus.clone(),
        services.worker_task_manager.clone(),
        turn_port,
        cancellation_port,
        slash_command_port,
        capability_port,
        backend_binary_path,
        aionui_team::TeamPromptDumpConfig::from_data_dir(&services.data_dir, services.dump_prompts),
    );
    spawn_assistant_mcp_binding_watcher(services.event_bus.subscribe(), Arc::clone(&service));
    service.with_project_service(Arc::new(services.project_service.clone()));
    // Path-2 cascade: removing a team drops its `user_order` row (sidebar §4.3).
    service.with_user_order_store(services.user_order_store.clone());
    // Members spawned from a resident role are woken with its charter and
    // memory and held to its team-tool permission table.
    service.with_role_port(Arc::new(role_team_port(services)));
    TeamRouterState {
        service,
        active_leases: services.active_lease_registry.clone(),
    }
}

/// Build the default `CronRouterState` from application services.
pub fn build_cron_state(services: &AppServices) -> CronRouterState {
    let pool = services.database.pool().clone();
    let cron_repo: Arc<dyn aionui_db::ICronRepository> = Arc::new(aionui_db::SqliteCronRepository::new(pool.clone()));
    let agent_metadata_repo: Arc<dyn IAgentMetadataRepository> = Arc::new(SqliteAgentMetadataRepository::new(pool));

    // Reuse the app-level ConversationService (AppServices is the sole service
    // construction center). A separate instance carries its own
    // background-watcher registry — `ensure_background_watcher` is idempotent
    // only within one instance — so a cron-triggered conversation would get a
    // second BackgroundStreamWatcher on the same agent broadcast channel and
    // every CLI-initiated (orphan) turn would be persisted twice.
    let conv_service = services.conversation_service.clone();

    let executor = Arc::new(
        aionui_cron::executor::JobExecutor::new(
            services.worker_task_manager.clone(),
            conv_service.conversation_repo().clone(),
            Arc::new(conv_service.clone()),
            services.work_dir.clone(),
            services.data_dir.clone(),
            services.event_bus.clone(),
            services.agent_registry.clone(),
        )
        .with_role_port(Arc::new(RoleServiceCronPort {
            roles: role_team_port(services),
            conversations: conv_service.conversation_repo().clone(),
            broadcaster: services.event_bus.clone(),
        })),
    );

    let tick_service_ref: Arc<CronServiceTickRef> = Arc::new(CronServiceTickRef::default());
    let tick_ref = tick_service_ref.clone();
    let scheduler = Arc::new(aionui_cron::scheduler::CronScheduler::new(Arc::new(
        move |tick: aionui_cron::scheduler::ScheduledTick| {
            let svc = tick_ref.0.lock().unwrap().clone();
            tokio::spawn(async move {
                if let Some(svc) = svc {
                    svc.tick(&tick.job_id, tick.scheduled_at).await;
                }
            });
        },
    )));

    let emitter = CronEventEmitter::new(services.event_bus.clone());
    let assistant_definition_repo = Arc::new(SqliteAssistantDefinitionRepository::new(
        services.database.pool().clone(),
    ));
    let assistant_overlay_repo = Arc::new(SqliteAssistantOverlayRepository::new(services.database.pool().clone()));
    let cron_service = Arc::new(aionui_cron::service::CronService::new(CronServiceDeps {
        repo: cron_repo,
        agent_metadata_repo,
        assistant_definition_repo,
        assistant_overlay_repo,
        skill_repo: services.skill_repo.clone(),
        scheduler,
        executor,
        emitter,
        data_dir: services.data_dir.clone(),
    }));

    tick_service_ref.0.lock().unwrap().replace(cron_service.clone());

    CronRouterState {
        cron_service,
        conversation_service: conv_service,
    }
}

/// Build the default `OfficeRouterState` from application services.
pub fn build_office_state(services: &AppServices) -> OfficeRouterState {
    let data_dir = services.data_dir.as_path();
    let allowed_roots = default_allowed_roots(Some(services.work_dir.as_path()));

    let spawner: Arc<dyn aionui_office::ProcessSpawner> =
        Arc::new(aionui_office::DefaultProcessSpawner::new(data_dir.to_path_buf()));
    let watch_manager = Arc::new(OfficecliWatchManager::new(spawner, services.event_bus.clone()));

    let conversion_service = Arc::new(ConversionService::with_data_dir(None, data_dir.to_path_buf()));
    let proxy_service = Arc::new(ProxyService::new(watch_manager.clone()));

    OfficeRouterState {
        watch_manager,
        conversion_service,
        proxy_service,
        allowed_roots,
        project: Arc::new(services.project_service.clone()),
    }
}

/// Build the default `ShellRouterState` from application services.
pub fn build_shell_state(services: &AppServices) -> ShellRouterState {
    let pool = services.database.pool().clone();
    let client_pref_repo = Arc::new(SqliteClientPreferenceRepository::new(pool));
    let client_pref_service = ClientPrefService::new(client_pref_repo);

    ShellRouterState {
        shell_service: Arc::new(aionui_shell::ShellService::new(Arc::new(
            aionui_shell::DefaultSystemOpener,
        ))),
        stt_service: Arc::new(aionui_shell::SttService::new(reqwest::Client::new())),
        client_pref_service,
    }
}

/// Helper to break the circular reference between CronScheduler and CronService.
#[derive(Default)]
struct CronServiceTickRef(std::sync::Mutex<Option<Arc<aionui_cron::service::CronService>>>);

/// Build the default extension-related router states.
///
/// Returns `(ExtensionRouterState, HubRouterState, SkillRouterState)`.
pub async fn build_extension_states(
    services: &AppServices,
) -> (ExtensionRouterState, HubRouterState, SkillRouterState) {
    let skill_data_dir = services.data_dir.clone();

    let state_store = ExtensionStateStore::new(resolve_state_file_path(&skill_data_dir));
    let registry = ExtensionRegistry::new(state_store, services.event_bus.clone(), services.app_version.clone());

    let hub_dir = resolve_install_target_dir_for_data_dir(&skill_data_dir);
    let index_manager = HubIndexManager::new(hub_dir, registry.clone());
    let installer = HubInstaller::new(index_manager.clone(), registry.clone());

    let ext_paths_mgr = Arc::new(ExternalPathsManager::new(&skill_data_dir).await);

    let ext_state = ExtensionRouterState {
        registry: registry.clone(),
    };

    let hub_state = HubRouterState {
        index_manager,
        installer,
    };

    let skill_state = SkillRouterState {
        skill_paths: services.skill_paths.as_ref().clone(),
        skill_repo: services.skill_repo.clone(),
        external_paths_manager: ext_paths_mgr,
        assistant_dispatcher: None,
    };

    (ext_state, hub_state, skill_state)
}

/// Build the `WsHandlerState` from application services with an explicit inbound
/// `router`. Callers supply the filesystem-monitor router in production and a
/// no-op router for router-only/test assembly.
pub fn build_ws_state(services: &AppServices, router: Arc<dyn MessageRouter>) -> WsHandlerState {
    if services.local {
        return WsHandlerState {
            manager: services.ws_manager.clone(),
            router,
            token_validator: Arc::new(|_| true),
            token_user_resolver: Arc::new(|_| Box::pin(async { Some("system_default_user".to_owned()) })),
            token_extractor: Arc::new(|_| Some("local".into())),
        };
    }

    let jwt_service = services.jwt_service.clone();
    let token_validator = Arc::new(move |token: &str| jwt_service.verify(token).is_ok());
    let jwt_service = services.jwt_service.clone();
    let user_repo = services.user_repo.clone();
    let identity_mode = services.identity_mode;
    let token_user_resolver: TokenUserResolver = Arc::new(move |token: String| {
        let jwt_service = jwt_service.clone();
        let user_repo = user_repo.clone();
        Box::pin(async move {
            let payload = jwt_service.verify(&token).ok()?;
            let user = user_repo.find_active_by_id(&payload.user_id).await.ok()??;
            if identity_mode == IdentityMode::AionPro && user.user_type != aionui_db::UserType::Aionpro {
                return None;
            }
            (payload.session_generation == user.session_generation).then_some(user.id)
        })
    });

    let token_extractor = Arc::new(|headers: &axum::http::HeaderMap| extract_token_from_ws_headers(headers));

    WsHandlerState {
        manager: services.ws_manager.clone(),
        router,
        token_validator,
        token_user_resolver,
        token_extractor,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use std::sync::{Arc, Mutex};
    use std::time::Duration;

    // T-B4 — concurrent-startup contention gets a distinct boundary stage so it
    // is not misreported as local data corruption (Sentry 135525166).
    #[test]
    fn concurrent_contention_maps_to_distinct_bootstrap_stage() {
        let contended =
            assistant_bootstrap_build_error(AssistantError::ConcurrentBootstrapContention("contended".into()));
        assert_eq!(contended.stage(), "router.assistant.bootstrap.concurrency_contended");

        let other = assistant_bootstrap_build_error(AssistantError::Internal("boom".into()));
        assert_eq!(other.stage(), "router.assistant.bootstrap");
    }

    use crate::AppConfig;
    use aionui_ai_agent::types::{AIONUI_BASE_URL_ENV, AIONUI_HELPER_BIN_ENV, BuildTaskOptions, SendMessageData};
    use aionui_ai_agent::{
        AgentError, AgentInstance, AgentSendError, AgentStreamEvent, IAgentTask, IMockAgent, IWorkerTaskManager,
        WorkerTaskManagerImpl,
    };
    use aionui_api_types::{CreateConversationRequest, SendMessageRequest};
    use aionui_channel::types::PluginType;
    use aionui_common::{AgentKillReason, AgentType, ConversationStatus, TimestampMs};
    use aionui_db::models::{AssistantSessionRow, UpsertAssistantDefinitionParams};
    use aionui_db::{
        IAssistantDefinitionRepository, IClientPreferenceRepository, IConversationRepository,
        SqliteAssistantDefinitionRepository, SqliteClientPreferenceRepository, SqliteConversationRepository,
    };
    use aionui_extension::{ExtensionSource, ScanPath};

    struct ChannelStateNoopAgent {
        conversation_id: String,
        workspace: String,
    }

    #[async_trait::async_trait]
    impl IAgentTask for ChannelStateNoopAgent {
        fn agent_type(&self) -> AgentType {
            AgentType::Aionrs
        }

        fn conversation_id(&self) -> &str {
            &self.conversation_id
        }

        fn workspace(&self) -> &str {
            &self.workspace
        }

        fn status(&self) -> Option<ConversationStatus> {
            Some(ConversationStatus::Finished)
        }

        fn last_activity_at(&self) -> TimestampMs {
            0
        }

        fn subscribe(&self) -> tokio::sync::broadcast::Receiver<AgentStreamEvent> {
            let (tx, _) = tokio::sync::broadcast::channel(1);
            tx.subscribe()
        }

        async fn send_message(&self, _data: SendMessageData) -> Result<(), AgentSendError> {
            Ok(())
        }

        async fn cancel(&self) -> Result<(), AgentError> {
            Ok(())
        }

        fn kill(&self, _reason: Option<AgentKillReason>) -> Result<(), AgentError> {
            Ok(())
        }
    }

    impl IMockAgent for ChannelStateNoopAgent {}

    type CapturedRuntimeEnv = Arc<Mutex<Vec<Vec<(String, String)>>>>;

    fn mock_worker_task_manager() -> Arc<dyn IWorkerTaskManager> {
        let factory = Arc::new(|opts: BuildTaskOptions| {
            Box::pin(async move {
                Ok(AgentInstance::Mock(Arc::new(ChannelStateNoopAgent {
                    conversation_id: opts.conversation_id().to_owned(),
                    workspace: opts.context.workspace.path,
                })))
            }) as futures_util::future::BoxFuture<'static, Result<AgentInstance, AgentError>>
        });

        Arc::new(WorkerTaskManagerImpl::new(factory))
    }

    fn capturing_worker_task_manager(captured_env: CapturedRuntimeEnv) -> Arc<dyn IWorkerTaskManager> {
        let factory = Arc::new(move |opts: BuildTaskOptions| {
            let captured_env = captured_env.clone();
            Box::pin(async move {
                let conversation_id = opts.conversation_id().to_owned();
                let workspace = opts.context.workspace.path.clone();
                captured_env.lock().unwrap().push(opts.context.runtime_env.clone());
                Ok(AgentInstance::Mock(Arc::new(ChannelStateNoopAgent {
                    conversation_id,
                    workspace,
                })))
            }) as futures_util::future::BoxFuture<'static, Result<AgentInstance, AgentError>>
        });

        Arc::new(WorkerTaskManagerImpl::new(factory))
    }

    async fn wait_for_captured_env(captured_env: &CapturedRuntimeEnv) -> Vec<(String, String)> {
        for _ in 0..50 {
            if let Some(env) = captured_env.lock().unwrap().first().cloned() {
                return env;
            }
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        panic!("expected task options to be captured");
    }

    fn make_send_message_request() -> SendMessageRequest {
        serde_json::from_value(serde_json::json!({
            "content": "Check runtime env"
        }))
        .unwrap()
    }

    fn channel_state_assistant_definition() -> UpsertAssistantDefinitionParams<'static> {
        UpsertAssistantDefinitionParams {
            id: "asstdef-channel-state-aionrs",
            assistant_id: "bare-channel-aionrs",
            source: "generated",
            owner_type: "system",
            source_ref: Some("bare-channel-aionrs"),
            name: "Bare Channel Aionrs",
            name_i18n: "{}",
            description: Some("Channel state regression assistant"),
            description_i18n: "{}",
            avatar_type: "emoji",
            avatar_value: Some("A"),
            agent_id: "632f31d2",
            rule_resource_type: "user_file",
            rule_resource_ref: None,
            recommended_prompts: "[]",
            recommended_prompts_i18n: "{}",
            default_model_mode: "auto",
            default_model_value: None,
            default_permission_mode: "auto",
            default_permission_value: None,
            default_thought_level_mode: "auto",
            default_thought_level_value: None,
            default_skills_mode: "auto",
            default_skill_ids: "[]",
            custom_skill_names: "[]",
            default_disabled_builtin_skill_ids: "[]",
            default_mcps_mode: "auto",
            default_mcp_ids: "[]",
        }
    }

    #[tokio::test]
    async fn build_ws_state_rejects_stale_session_generation() {
        let db = aionui_db::init_database_memory().await.unwrap();
        let services = AppServices::from_config(db, &AppConfig::default()).await.unwrap();
        let ws_state = build_ws_state(&services, std::sync::Arc::new(aionui_realtime::NoopMessageRouter));
        let token = services
            .jwt_service
            .sign_with_session_generation("system_default_user", "admin", 0)
            .unwrap();

        let resolved = (ws_state.token_user_resolver)(token.clone()).await;
        assert_eq!(resolved.as_deref(), Some("system_default_user"));

        services
            .user_repo
            .increment_session_generation("system_default_user")
            .await
            .unwrap();

        let resolved = (ws_state.token_user_resolver)(token).await;
        assert_eq!(resolved, None);

        services.database.close().await;
    }

    #[tokio::test]
    async fn build_ws_state_aionpro_rejects_local_user_token() {
        let db = aionui_db::init_database_memory().await.unwrap();
        let config = AppConfig {
            identity_mode: IdentityMode::AionPro,
            bootstrap_secret: Some("bootstrap-secret".to_owned()),
            ..AppConfig::default()
        };
        let services = AppServices::from_config(db, &config).await.unwrap();
        let ws_state = build_ws_state(&services, std::sync::Arc::new(aionui_realtime::NoopMessageRouter));
        let token = services
            .jwt_service
            .sign_with_session_generation("system_default_user", "admin", 0)
            .unwrap();

        let resolved = (ws_state.token_user_resolver)(token).await;
        assert_eq!(resolved, None);

        services.database.close().await;
    }

    #[tokio::test]
    async fn build_channel_message_service_uses_app_conversation_service_for_assistant_bindings() {
        let db = aionui_db::init_database_memory().await.unwrap();
        let services = AppServices::from_config(db, &AppConfig::default())
            .await
            .unwrap()
            .with_worker_task_manager(mock_worker_task_manager());

        let pool = services.database.pool().clone();
        let definition_repo = SqliteAssistantDefinitionRepository::new(pool.clone());
        definition_repo
            .upsert(&channel_state_assistant_definition())
            .await
            .unwrap();

        let pref_repo = SqliteClientPreferenceRepository::new(pool.clone());
        pref_repo
            .upsert_batch(
                "system_default_user",
                &[(
                    "assistant.weixin.agent",
                    r#"{"assistant_id":"bare-channel-aionrs","name":"Weixin Aionrs"}"#,
                )],
            )
            .await
            .unwrap();

        let settings = build_channel_settings_service(&services, None);
        let message_service = build_channel_message_service(&services, settings).await;
        let session = AssistantSessionRow {
            id: "session-channel-state".to_owned(),
            user_id: "channel-user-state".to_owned(),
            agent_type: "aionrs".to_owned(),
            conversation_id: None,
            workspace: None,
            chat_id: Some("wx-chat-state".to_owned()),
            created_at: 1,
            last_activity: 1,
        };

        let first = message_service
            .send_to_agent("system_default_user", &session, "hello", PluginType::Weixin)
            .await
            .unwrap();

        let conversation_repo = SqliteConversationRepository::new(pool);
        let user_id = conversation_repo
            .owner_user_id(&first.conversation_id)
            .await
            .unwrap()
            .expect("channel-created conversation should have an owner");
        let snapshot = conversation_repo
            .get_assistant_snapshot(&user_id, &first.conversation_id)
            .await
            .unwrap()
            .expect("channel-created conversation should persist assistant snapshot");
        let conversation = conversation_repo
            .get(&user_id, &first.conversation_id)
            .await
            .unwrap()
            .expect("channel-created conversation should be persisted");

        assert_eq!(snapshot.assistant_id, "bare-channel-aionrs");
        assert_eq!(snapshot.agent_id, "632f31d2");
        assert_eq!(conversation.r#type, AgentType::Aionrs.serde_name());
        assert_eq!(conversation.name, "Weixin Aionrs");

        let second_session = AssistantSessionRow {
            conversation_id: Some(first.conversation_id.clone()),
            ..session
        };
        let second = message_service
            .send_to_agent("system_default_user", &second_session, "again", PluginType::Weixin)
            .await
            .unwrap();
        assert_eq!(second.conversation_id, first.conversation_id);

        services.database.close().await;
    }

    #[tokio::test]
    async fn build_cron_state_conversation_service_injects_runtime_helper_context() {
        let tmp = tempfile::TempDir::new().unwrap();
        let workspace = tmp.path().join("workspace");
        std::fs::create_dir_all(&workspace).unwrap();
        let config = AppConfig {
            data_dir: tmp.path().join("data"),
            work_dir: tmp.path().join("work"),
            ..Default::default()
        };
        let db = aionui_db::init_database_memory().await.unwrap();
        let captured_env = Arc::new(Mutex::new(Vec::new()));
        let task_manager = capturing_worker_task_manager(captured_env.clone());
        let services = AppServices::from_config(db, &config)
            .await
            .unwrap()
            .with_worker_task_manager(task_manager.clone());
        let cron = build_cron_state(&services);
        let conversation = cron
            .conversation_service
            .create(
                "system_default_user",
                serde_json::from_value::<CreateConversationRequest>(serde_json::json!({
                    "type": "acp",
                    "extra": {
                        "workspace": workspace,
                        "custom_workspace": true
                    }
                }))
                .unwrap(),
            )
            .await
            .unwrap();

        cron.conversation_service
            .send_message(
                "system_default_user",
                &conversation.id,
                make_send_message_request(),
                &task_manager,
            )
            .await
            .unwrap();

        let env = wait_for_captured_env(&captured_env).await;
        assert!(
            env.iter()
                .any(|(key, value)| key == AIONUI_HELPER_BIN_ENV && !value.is_empty()),
            "cron conversation runtime env should include AIONUI_HELPER_BIN"
        );
        assert!(
            env.contains(&(AIONUI_BASE_URL_ENV.to_owned(), config.local_base_url())),
            "cron conversation runtime env should include AIONUI_BASE_URL"
        );

        services.database.close().await;
    }

    /// The cron path must share the app-level `ConversationService` (a clone,
    /// so all `Arc` internals — including the background-watcher registry —
    /// are shared) rather than construct its own instance. A second instance
    /// carries its own watcher registry: `ensure_background_watcher` is
    /// idempotent only within one instance, so a cron-triggered conversation
    /// got a SECOND `BackgroundStreamWatcher` subscribed to the same agent
    /// broadcast channel and every CLI-initiated (orphan) turn's text and
    /// thinking rows were persisted twice.
    #[tokio::test]
    async fn build_cron_state_reuses_app_conversation_service() {
        let tmp = tempfile::TempDir::new().unwrap();
        let config = AppConfig {
            data_dir: tmp.path().join("data"),
            work_dir: tmp.path().join("work"),
            ..Default::default()
        };
        let db = aionui_db::init_database_memory().await.unwrap();
        let services = AppServices::from_config(db, &config).await.unwrap();

        let cron = build_cron_state(&services);

        assert!(
            Arc::ptr_eq(
                cron.conversation_service.conversation_repo(),
                services.conversation_service.conversation_repo(),
            ),
            "cron's ConversationService must be a clone of AppServices' instance, \
             not an independently constructed one"
        );

        services.database.close().await;
    }

    #[tokio::test]
    async fn build_extension_states_uses_host_app_version_for_engine_filtering() {
        let tmp = tempfile::TempDir::new().unwrap();
        let data_dir = tmp.path().join("data");
        let ext_root = tmp.path().join("extensions");
        let ext_dir = ext_root.join("demo-ext");

        std::fs::create_dir_all(&ext_dir).unwrap();
        std::fs::write(
            ext_dir.join("aion-extension.json"),
            serde_json::to_vec_pretty(&serde_json::json!({
                "name": "demo-ext",
                "version": "1.0.0",
                "engine": {
                    "aionui": "^2.0.0"
                }
            }))
            .unwrap(),
        )
        .unwrap();

        let db = aionui_db::init_database_memory().await.unwrap();
        let config = AppConfig {
            data_dir: data_dir.clone(),
            work_dir: data_dir,
            app_version: "2.1.0".to_string(),
            ..Default::default()
        };
        let services = AppServices::from_config(db, &config).await.unwrap();

        let (ext_state, _hub_state, _skill_state) = build_extension_states(&services).await;
        ext_state
            .registry
            .initialize_with_scan_paths(vec![ScanPath {
                path: ext_root,
                source: ExtensionSource::Local,
            }])
            .await
            .unwrap();

        let loaded = ext_state.registry.get_loaded_extensions().await;
        assert_eq!(loaded.len(), 1);
        assert_eq!(loaded[0].name, "demo-ext");

        services.database.close().await;
    }
}
