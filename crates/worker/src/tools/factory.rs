use std::future::Future;
use std::path::PathBuf;
use std::sync::{Arc, LazyLock, RwLock};

use async_trait::async_trait;
use nenjo::manifest::AgentManifest;
use nenjo::skills::{SkillProvider, SkillRuntimeState};
use nenjo::{
    LocalRuntimeExecutionWatcher, ToolAutonomy, ToolContext, ToolFactory, ToolSecurity,
    WatchExecutionRunTool,
};
use nenjo_platform::{
    ManifestAccessPolicy, ManifestMcpBackend, PlatformResourceIdStore, PlatformResourceKind,
    ScopeResource,
    artifact_tools::{PlatformArtifactToolsBackend, add_artifact_tools},
    task_tools::add_task_tools,
    tools::{
        PlatformNotificationEmitter, PlatformNotificationToolsBackend, add_manifest_tools,
        add_notification_tools,
    },
};

use crate::bootstrap::{
    load_cached_agent_model_assignments, load_cached_capability_defaults, load_cached_model_runtime,
};
use crate::config::Config;
use crate::external_mcp::ExternalMcpPool;
use crate::media::{ModelAssignmentResolver, ResourceRef};
use crate::providers::ModelProviderRegistry;
use crate::skills::{LocalSkillProvider, SkillRegistry, SkillToolSet};

use super::file_delete::ProtectedProjectPaths;
use super::file_mutation::FileMutationCoordinator;
use super::native_media::tool_name;
use super::platform_services::PlatformToolServices;
use super::script::SCRIPT_TOOL_NAME;
use super::script::engine::ScriptLimits;
use super::script::package::resolve_script_tools;
use super::script::{ScriptHarnessContext, script_dispatchable};
use super::{
    AutonomyLevel, FileDeleteTool, FileEditTool, FileReadTool, FileWriteTool, HttpRequestTool,
    ListInstalledSkillsTool, NativeMediaTool, ReadPdfPagesTool, RepoStatusTool, RuntimeAdapter,
    ScriptTool, SearchTool, SecurityPolicy, ShellTool, SkillMcpTool, Tool, UseSkillTool,
    WebFetchTool, WebSearchTool,
};
use crate::bootstrap::load_cached_script_tools;
use nenjo_tool_api::ToolOrigin;

tokio::task_local! {
    static PLATFORM_NOTIFICATION_EMITTER: Arc<dyn PlatformNotificationEmitter>;
}

static REGISTERED_PLATFORM_NOTIFICATION_EMITTER: LazyLock<
    RwLock<Option<Arc<dyn PlatformNotificationEmitter>>>,
> = LazyLock::new(|| RwLock::new(None));

/// Process-local notification transport used when tool construction happens in
/// a task spawned outside the Tokio task-local notification scope.
///
/// This is intentionally transport only. The transcript identity for a
/// notification comes from `ToolContext::current_session_id`, which routine
/// execution sets to the stable step run id.
pub(crate) struct PlatformNotificationEmitterRegistration {
    emitter: Arc<dyn PlatformNotificationEmitter>,
}

impl Drop for PlatformNotificationEmitterRegistration {
    fn drop(&mut self) {
        let Ok(mut emitter) = REGISTERED_PLATFORM_NOTIFICATION_EMITTER.write() else {
            return;
        };
        let should_remove = emitter
            .as_ref()
            .is_some_and(|current| Arc::ptr_eq(current, &self.emitter));
        if should_remove {
            *emitter = None;
        }
    }
}

pub(crate) fn register_platform_notification_emitter(
    emitter: Arc<dyn PlatformNotificationEmitter>,
) -> PlatformNotificationEmitterRegistration {
    if let Ok(mut current) = REGISTERED_PLATFORM_NOTIFICATION_EMITTER.write() {
        *current = Some(emitter.clone());
    }
    PlatformNotificationEmitterRegistration { emitter }
}

fn registered_platform_notification_emitter() -> Option<Arc<dyn PlatformNotificationEmitter>> {
    REGISTERED_PLATFORM_NOTIFICATION_EMITTER
        .read()
        .ok()
        .and_then(|emitter| emitter.as_ref().cloned())
}

pub(crate) async fn with_platform_notification_emitter<F, T>(
    emitter: Arc<dyn PlatformNotificationEmitter>,
    future: F,
) -> T
where
    F: Future<Output = T>,
{
    PLATFORM_NOTIFICATION_EMITTER.scope(emitter, future).await
}

/// A tool factory that builds per-agent tool sets for the worker runtime.
///
/// Uses the agent's configuration, security policy, MCP server pool, and
/// manifest backend to build a complete tool set per agent.
pub struct WorkerToolFactory<R>
where
    R: RuntimeAdapter,
{
    security: Arc<SecurityPolicy>,
    runtime: Arc<R>,
    config: Config,
    provider_registry: Arc<ModelProviderRegistry>,
    external_mcp: Arc<ExternalMcpPool>,
    skill_registry: Arc<SkillRegistry>,
    platform: PlatformToolServices,
    local_execution_watcher: LocalRuntimeExecutionWatcher,
    file_mutations: Arc<FileMutationCoordinator>,
    shell_admission: nenjo::concurrency::AdmissionPool,
    session_history: Option<crate::tools::session_history::SessionHistoryBackend>,
    session_search: Option<Arc<nenjo_harness::SessionSearchService>>,
}

impl<R> WorkerToolFactory<R>
where
    R: RuntimeAdapter + 'static,
{
    #[allow(dead_code)]
    pub(crate) fn new(
        security: impl Into<Arc<SecurityPolicy>>,
        runtime: R,
        config: Config,
        platform: PlatformToolServices,
        external_mcp: Arc<ExternalMcpPool>,
    ) -> Self {
        Self::with_skill_registry(
            security,
            runtime,
            config,
            platform,
            external_mcp,
            Arc::new(SkillRegistry::default()),
        )
    }

    pub(crate) fn with_skill_registry(
        security: impl Into<Arc<SecurityPolicy>>,
        runtime: R,
        config: Config,
        platform: PlatformToolServices,
        external_mcp: Arc<ExternalMcpPool>,
        skill_registry: Arc<SkillRegistry>,
    ) -> Self {
        let provider_registry = Arc::new(ModelProviderRegistry::new((&config).into()));
        Self::with_skill_registry_and_provider_registry(
            security,
            runtime,
            config,
            provider_registry,
            platform,
            external_mcp,
            skill_registry,
        )
    }

    pub(crate) fn with_skill_registry_and_provider_registry(
        security: impl Into<Arc<SecurityPolicy>>,
        runtime: R,
        config: Config,
        provider_registry: Arc<ModelProviderRegistry>,
        platform: PlatformToolServices,
        external_mcp: Arc<ExternalMcpPool>,
        skill_registry: Arc<SkillRegistry>,
    ) -> Self {
        let security = security.into();
        let runtime = Arc::new(runtime);
        let shell_admission = nenjo::concurrency::AdmissionPool::new(
            "shell processes",
            config.shell.max_concurrent_processes,
            config.shell.max_queued_processes,
            std::time::Duration::from_secs(config.shell.queue_timeout_secs),
        );
        Self {
            shell_admission,
            security,
            runtime,
            config,
            provider_registry,
            external_mcp,
            skill_registry,
            platform,
            local_execution_watcher: LocalRuntimeExecutionWatcher::default(),
            file_mutations: Arc::new(FileMutationCoordinator::default()),
            session_history: None,
            session_search: None,
        }
    }

    /// Attach read-only session history tools backed by the worker's session
    /// runtime.
    pub(crate) fn with_session_history(
        mut self,
        backend: crate::tools::session_history::SessionHistoryBackend,
    ) -> Self {
        self.session_history = Some(backend);
        self
    }

    /// Attach index-backed full-text session search.
    pub(crate) fn with_session_search(
        mut self,
        service: Arc<nenjo_harness::SessionSearchService>,
    ) -> Self {
        self.session_search = Some(service);
        self
    }

    pub(crate) fn with_local_execution_watcher(
        mut self,
        watcher: LocalRuntimeExecutionWatcher,
    ) -> Self {
        self.local_execution_watcher = watcher;
        self
    }

    /// Build the base tool set (always included).
    pub fn base_tools(&self) -> Vec<Arc<dyn Tool>> {
        self.base_tools_with(&self.security, Arc::new(SkillRuntimeState::default()))
    }

    /// Build the base tool set with a given security policy.
    fn base_tools_with(
        &self,
        security: &Arc<SecurityPolicy>,
        skill_runtime: Arc<SkillRuntimeState>,
    ) -> Vec<Arc<dyn Tool>> {
        let mut tools: Vec<Arc<dyn Tool>> = vec![
            Arc::new(
                ShellTool::with_skill_runtime(
                    security.clone(),
                    self.runtime.clone(),
                    skill_runtime.clone(),
                )
                .with_timeout_secs(self.config.shell.timeout_secs)
                .with_admission_pool(self.shell_admission.clone()),
            ),
            Arc::new(FileReadTool::new(security.clone())),
            Arc::new(FileWriteTool::with_coordinator(
                security.clone(),
                self.file_mutations.clone(),
            )),
            Arc::new(FileEditTool::with_coordinator(
                security.clone(),
                self.file_mutations.clone(),
            )),
            Arc::new(FileDeleteTool::with_coordinator(
                security.clone(),
                self.file_mutations.clone(),
                Some(ProtectedProjectPaths::new(
                    self.config.workspace_dir.clone(),
                )),
            )),
            Arc::new(RepoStatusTool::new(security.clone())),
            Arc::new(SearchTool::new(security.clone())),
        ];
        match self.skill_registry.tool_set() {
            SkillToolSet::None => {}
            SkillToolSet::Activation => {
                self.add_skill_activation_tools(security, skill_runtime.clone(), &mut tools);
            }
            SkillToolSet::ActivationWithMcp => {
                self.add_skill_activation_tools(security, skill_runtime.clone(), &mut tools);
                tools.push(Arc::new(SkillMcpTool::new(
                    self.external_mcp.clone(),
                    skill_runtime,
                )));
            }
        }
        tools
    }

    fn add_skill_activation_tools(
        &self,
        security: &Arc<SecurityPolicy>,
        skill_runtime: Arc<SkillRuntimeState>,
        tools: &mut Vec<Arc<dyn Tool>>,
    ) {
        let skill_provider: Arc<dyn SkillProvider> = Arc::new(LocalSkillProvider::with_mcp_pool(
            self.skill_registry.clone(),
            security.clone(),
            self.external_mcp.clone(),
        ));
        tools.push(Arc::new(UseSkillTool::new(
            skill_provider.clone(),
            skill_runtime,
        )));
        tools.push(Arc::new(ListInstalledSkillsTool::new(skill_provider)));
    }

    /// Build all tools for an agent with a given security policy.
    async fn build_tools(
        &self,
        agent: &AgentManifest,
        security: &Arc<SecurityPolicy>,
        tool_context: ToolContext,
    ) -> Vec<Arc<dyn Tool>> {
        let skill_runtime = Arc::new(SkillRuntimeState::default());
        let mut tools = self.base_tools_with(security, skill_runtime);

        if let Some(backend) = self.session_history.clone() {
            for tool in crate::tools::session_history::session_history_tools(
                backend,
                self.session_search.clone(),
            ) {
                tools.push(tool);
            }
        }

        // MCP tools are exposed only when their server is assigned to the agent.
        if !agent.mcp_servers.is_empty() {
            let execution_namespace = mcp_execution_namespace(tool_context.current_session_id);
            let mcp_tools = self
                .external_mcp
                .tools_for_agent(
                    &agent.mcp_servers,
                    if agent.platform_scopes.is_empty() {
                        None
                    } else {
                        Some(&agent.platform_scopes)
                    },
                    &execution_namespace,
                )
                .await;
            // Convert Box<dyn Tool> → Arc<dyn Tool>
            for tool in mcp_tools {
                tools.push(Arc::from(tool));
            }
        }

        let policy = ManifestAccessPolicy::new(agent.platform_scopes.clone());

        let manifest_backend = self.platform.manifest_backend.as_ref().map(|backend| {
            Arc::new(
                backend
                    .as_ref()
                    .clone()
                    .with_current_library_slug(tool_context.project_slug.clone()),
            ) as Arc<dyn ManifestMcpBackend>
        });

        if let Some(backend) = manifest_backend.as_ref() {
            add_manifest_tools(&mut tools, backend.clone(), &policy);
        }

        add_task_tools(&mut tools, self.platform.task_backend.clone(), &policy);
        let artifact_backend = self
            .platform
            .platform_client
            .as_ref()
            .zip(self.platform.payload_encoder.as_ref())
            .zip(self.platform.artifact_materializer.as_ref())
            .map(
                |((client, encoder), materializer)| PlatformArtifactToolsBackend {
                    client: Arc::clone(client),
                    payload_encoder: encoder.clone(),
                    cached_org_id: self.platform.cached_org_id,
                    workspace_root: security.workspace_dir.clone(),
                    materializer: Arc::clone(materializer),
                },
            );
        let pdf_pages_backend = artifact_backend.clone();
        add_artifact_tools(&mut tools, artifact_backend, &policy);
        if policy.can_read_resource(ScopeResource::Artifacts)
            && !tools.iter().any(|tool| tool.name() == "read_pdf_pages")
            && let Some(backend) = pdf_pages_backend
        {
            tools.push(Arc::new(ReadPdfPagesTool::new(
                backend,
                self.config.pdf.clone(),
            )));
        }
        if policy.can_read_resource(ScopeResource::Tasks) {
            tools.push(Arc::new(WatchExecutionRunTool::new(
                self.local_execution_watcher.clone(),
            )));
        }

        let notification_sink = PLATFORM_NOTIFICATION_EMITTER
            .try_with(|emitter| emitter.clone())
            .ok()
            .or_else(registered_platform_notification_emitter);
        let notification_backend = self
            .platform
            .platform_client
            .as_ref()
            .zip(self.platform.payload_encoder.as_ref())
            .map(
                |(client, payload_encoder)| PlatformNotificationToolsBackend {
                    client: client.clone(),
                    payload_encoder: payload_encoder.clone(),
                    cached_org_id: self.platform.cached_org_id,
                    agent: agent.slug.clone(),
                    current_session_id: tool_context.current_session_id,
                    notification_sink,
                },
            );
        add_notification_tools(&mut tools, notification_backend, &policy);

        // Web fetch (always included with config, deny-by-default via allowed_hosts)
        if self.config.web_fetch.enabled {
            tools.push(Arc::new(WebFetchTool::from_config(
                security.clone(),
                &self.config.web_fetch,
                self.config.web.allow_private_hosts,
            )));
        }

        // Web search
        if self.config.web_search.enabled {
            tools.push(Arc::new(WebSearchTool::from_config(
                &self.config.web_search,
            )));
        }

        // HTTP request. An enabled tool with no allowlist would fail every
        // call, so keep it out of the model-facing surface until configured.
        if self.config.http_request.enabled {
            if self.config.http_request.allowed_hosts.is_empty() {
                tracing::warn!(
                    "http_request is enabled but http_request.allowed_hosts is empty; hiding the tool"
                );
            } else {
                tools.push(Arc::new(HttpRequestTool::new(
                    security.clone(),
                    self.config.http_request.allowed_hosts.clone(),
                    self.config.web.allow_private_hosts,
                    self.config.http_request.max_response_size,
                    self.config.http_request.timeout_secs,
                )));
            }
        }

        self.add_native_media_tools(agent, &mut tools);

        // Partition granted tools once: MCP tools land in `ctx.mcp`, host and
        // platform tools in `ctx.runtime`, and session/project identity in
        // `ctx.harness`. Harness-origin tools (agent invocation: abilities,
        // delegation, sub-agents, operation controls) are excluded — see
        // `script_dispatchable`. Both the interactive script tool and
        // package-shipped script tools dispatch through the same namespaces
        // (BOO-61).
        let mcp_tools: Vec<Arc<dyn Tool>> = tools
            .iter()
            .filter(|tool| tool.origin() == ToolOrigin::Mcp)
            .cloned()
            .collect();
        let runtime_tools: Vec<Arc<dyn Tool>> = tools
            .iter()
            .filter(|tool| {
                script_dispatchable(tool.as_ref())
                    && tool.origin() != ToolOrigin::Mcp
                    && tool.name() != SCRIPT_TOOL_NAME
            })
            .cloned()
            .collect();
        tools.push(Arc::new(ScriptTool::new(
            mcp_tools.clone(),
            runtime_tools.clone(),
            Some(ScriptHarnessContext {
                session_id: tool_context.current_session_id,
                project_slug: tool_context.project_slug.clone(),
            }),
        )));

        // Package-shipped script tools assigned to the agent run on the same
        // engine, with the same dispatch surface.
        if !agent.script_tools.is_empty() {
            let catalog = load_cached_script_tools(&self.config.manifests_dir);
            let mut taken_names: std::collections::HashSet<String> =
                tools.iter().map(|tool| tool.name().to_string()).collect();
            let (package_tools, problems) = resolve_script_tools(
                &agent.script_tools,
                &catalog,
                mcp_tools,
                runtime_tools,
                ScriptLimits::default(),
            );
            for problem in problems {
                tracing::warn!(agent = %agent.slug, "{problem}");
            }
            for tool in package_tools {
                if !taken_names.insert(tool.name().to_string()) {
                    tracing::warn!(
                        agent = %agent.slug,
                        tool = %tool.name(),
                        "Skipping package script tool with duplicate name"
                    );
                    continue;
                }
                tools.push(tool);
            }
        }

        tools
    }

    fn add_native_media_tools(&self, agent: &AgentManifest, tools: &mut Vec<Arc<dyn Tool>>) {
        let resource_id = PlatformResourceIdStore::new(&self.config.manifests_dir)
            .get(PlatformResourceKind::Agent, &agent.slug)
            .ok()
            .flatten();
        let resource = ResourceRef {
            resource_type: "agent",
            resource_id,
            resource_slug: Some(agent.slug.as_str()),
        };

        let resolver = ModelAssignmentResolver::new(
            load_cached_model_runtime(&self.config.manifests_dir),
            load_cached_agent_model_assignments(&self.config.manifests_dir),
            load_cached_capability_defaults(&self.config.manifests_dir),
        );

        // Agent native media tools come from model_assignments only.
        // Org defaults apply only during resolve of a declared capability — they
        // do not invent tools for agents with no assignment declaration.
        let declared = resolver.assigned_capabilities(resource);
        if declared.is_empty() {
            return;
        }

        let mut tool_names = std::collections::HashSet::new();

        for capability in declared {
            let Ok(media_operation) = nenjo_models::MediaOperation::try_from(capability) else {
                continue;
            };
            let Some(name) = tool_name(media_operation) else {
                tracing::warn!(
                    capability = ?capability,
                    agent = %agent.slug,
                    "Skipping media capability without a worker tool"
                );
                continue;
            };
            if !tool_names.insert(name) {
                tracing::warn!(
                    capability = ?capability,
                    agent = %agent.slug,
                    "Skipping duplicate media capability assignment"
                );
                continue;
            }

            match resolver.resolve(resource, capability) {
                Ok(endpoint) => {
                    if let Some(media_provider) = endpoint.to_media_provider()
                        && let Some(tool) =
                            NativeMediaTool::new(media_provider, self.provider_registry.clone())
                    {
                        tools.push(Arc::new(tool));
                    }
                }
                Err(error) => {
                    tracing::warn!(
                        capability = ?capability,
                        agent = %agent.slug,
                        error = %error,
                        "Skipping unresolved media capability"
                    );
                }
            }
        }
    }
}

#[async_trait]
impl<R> ToolFactory for WorkerToolFactory<R>
where
    R: RuntimeAdapter + 'static,
{
    async fn create_tools(&self, agent: &AgentManifest) -> Vec<Arc<dyn Tool>> {
        self.build_tools(agent, &self.security, ToolContext::default())
            .await
    }

    async fn create_tools_with_security(
        &self,
        agent: &AgentManifest,
        security: Arc<ToolSecurity>,
    ) -> Vec<Arc<dyn Tool>> {
        let security = Arc::new(security_policy_from_sdk(
            &security,
            &self.security.allowed_runtime_roots,
        ));
        self.build_tools(agent, &security, ToolContext::default())
            .await
    }

    async fn create_tools_with_context(
        &self,
        agent: &AgentManifest,
        security: Arc<ToolSecurity>,
        context: ToolContext,
    ) -> Vec<Arc<dyn Tool>> {
        let security = Arc::new(security_policy_from_sdk(
            &security,
            &self.security.allowed_runtime_roots,
        ));
        self.build_tools(agent, &security, context).await
    }

    fn workspace_dir(&self) -> PathBuf {
        self.security.workspace_dir.clone()
    }
}

fn security_policy_from_sdk(policy: &ToolSecurity, runtime_roots: &[PathBuf]) -> SecurityPolicy {
    let mut security = SecurityPolicy::with_workspace_dir(policy.workspace_dir.clone());
    extend_runtime_roots(&mut security.allowed_runtime_roots, runtime_roots);
    security.autonomy = match policy.autonomy {
        ToolAutonomy::ReadOnly => AutonomyLevel::ReadOnly,
        ToolAutonomy::Supervised => AutonomyLevel::Supervised,
        ToolAutonomy::Full => AutonomyLevel::Full,
    };
    for name in &policy.forwarded_env_names {
        if let Ok(value) = std::env::var(name)
            && !security
                .forwarded_env
                .iter()
                .any(|(existing, _)| existing == name)
        {
            security.forwarded_env.push((name.clone(), value));
        }
    }
    security
}

fn extend_runtime_roots(target: &mut Vec<PathBuf>, roots: &[PathBuf]) {
    for root in roots {
        if !target.iter().any(|existing| existing == root) {
            target.push(root.clone());
        }
    }
}

fn mcp_execution_namespace(current_session_id: Option<uuid::Uuid>) -> String {
    match current_session_id {
        Some(session_id) => format!("nenjo-session-{session_id}"),
        None => format!("nenjo-ephemeral-{}", uuid::Uuid::new_v4()),
    }
}

#[cfg(test)]
mod browser_namespace_tests {
    use super::mcp_execution_namespace;

    #[test]
    fn stable_sessions_get_stable_namespaces() {
        let session_id = uuid::Uuid::new_v4();

        assert_eq!(
            mcp_execution_namespace(Some(session_id)),
            format!("nenjo-session-{session_id}")
        );
    }

    #[test]
    fn missing_sessions_do_not_share_persistent_state() {
        let first = mcp_execution_namespace(None);
        let second = mcp_execution_namespace(None);

        assert!(first.starts_with("nenjo-ephemeral-"));
        assert!(second.starts_with("nenjo-ephemeral-"));
        assert_ne!(first, second);
    }
}
