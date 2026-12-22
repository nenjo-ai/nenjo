use std::sync::Arc;

use super::*;
use crate::bootstrap::{ManifestRefreshHandle, WorkerManifestCache, WorkerManifestStore};
use crate::crypto::WorkerAuthProvider;
use crate::tools::NativeRuntime;
use crate::tools::platform_payload::PlatformPayloadEncoder;
use crate::tools::platform_services::PlatformToolServices;
use nenjo::agents::prompts::PromptConfig;
use nenjo::manifest::AgentManifest;
use nenjo::manifest::local::LocalManifestStore;
use nenjo::manifest::{
    AbilityManifest, CommandManifest, ContextBlockManifest, CouncilDelegationStrategy,
    CouncilManifest, DomainManifest, Manifest, ManifestResource, McpServerManifest, ModelManifest,
    ProjectManifest, RoutineManifest, SkillManifest,
};
use nenjo::{ManifestWriter, Slug, ToolFactory};
use nenjo_events::{EncryptedPayload, ModelAssignmentBinding};
use nenjo_models::MediaOperation;
use nenjo_platform::manifest_mcp::CommandsGetParams;
use nenjo_platform::{
    AbilitiesGetParams, AbilityManifestBackend, AgentManifestBackend, AgentsGetParams,
    CommandManifestBackend, ContextBlockManifestBackend, ContextBlocksGetParams,
    CouncilManifestBackend, CouncilsGetParams, DomainManifestBackend, DomainsGetParams,
    ModelManifestBackend, ModelsGetParams, PlatformManifestBackend, PlatformManifestClient,
    ProjectManifestBackend, ProjectsGetParams, RoutineManifestBackend, RoutinesGetParams,
    tools::PlatformNotificationEmitter,
};
use tempfile::tempdir;

fn cached_model(
    id: uuid::Uuid,
    slug: &str,
    model: &str,
    provider: &str,
    base_url: Option<&str>,
    capabilities: Vec<String>,
) -> crate::bootstrap::CachedModelManifest {
    crate::bootstrap::CachedModelManifest {
        id,
        manifest: ModelManifest {
            name: slug.into(),
            slug: Slug::derive(slug),
            description: None,
            model: model.into(),
            model_provider: provider.into(),
            temperature: None,
            context_window: None,
            estimated_bytes_per_token: None,
            base_url: base_url.map(str::to_owned),
            native_tools: Vec::new(),
            capabilities: capabilities
                .into_iter()
                .map(|capability| capability.parse().expect("valid capability fixture"))
                .collect(),
            input_modalities: Vec::new(),
            output_modalities: Vec::new(),
            execution_modes: Vec::new(),
        },
    }
}

fn cached_agent(
    id: uuid::Uuid,
    name: &str,
    slug: Slug,
    model_assignments: Vec<ModelAssignmentBinding>,
) -> crate::bootstrap::CachedAgentManifest {
    crate::bootstrap::CachedAgentManifest {
        id,
        manifest: AgentManifest {
            name: name.into(),
            slug,
            description: None,
            prompt_config: PromptConfig::default(),
            color: None,
            model: None,
            domains: Vec::new(),
            platform_scopes: Vec::new(),
            mcp_servers: Vec::new(),
            script_tools: Vec::new(),
            media: Vec::new(),
            abilities: Vec::new(),
            prompt_locked: false,
            source_type: None,
            metadata: serde_json::json!({}),
        },
        model_assignments,
    }
}

struct TestNotificationSink;

impl PlatformNotificationEmitter for TestNotificationSink {
    fn send_push_notification(
        &self,
        _agent: &str,
        _current_session_id: Option<uuid::Uuid>,
        _title: Option<&str>,
        _encrypted_payload: EncryptedPayload,
        _recipient: Option<nenjo_platform::tools::PlatformNotificationRecipient>,
    ) -> anyhow::Result<()> {
        Ok(())
    }
}

fn test_platform_services(
    config: &crate::config::Config,
    auth_provider: Arc<WorkerAuthProvider>,
) -> PlatformToolServices {
    let manifest_cache = Arc::new(WorkerManifestCache {
        manifests_dir: config.manifests_dir.clone(),
        workspace_dir: config.workspace_dir.clone(),
        state_dir: config.state_dir.clone(),
        config_dir: config.config_dir.clone(),
    });
    let manifest_store = Arc::new(WorkerManifestStore::new(
        manifest_cache,
        ManifestRefreshHandle::default(),
    ));
    let platform_client = PlatformManifestClient::new(config.backend_api_url(), &config.api_key)
        .map(Arc::new)
        .ok();
    PlatformToolServices::new(
        super::platform_services::PlatformToolServiceDependencies {
            manifest_store,
            platform_client,
            payload_encoder: PlatformPayloadEncoder::new(auth_provider),
        },
        super::platform_services::PlatformToolServiceConfig {
            cached_org_id: None,
            workspace_dir: config.workspace_dir.clone(),
            library_dir: config.config_dir.join("library"),
            state_dir: config.state_dir.clone(),
            read_only_manifest: None,
        },
    )
}

#[tokio::test]
async fn worker_factory_hides_skill_tools_when_registry_is_empty() {
    let temp = tempdir().unwrap();
    let root = temp.path();

    let config = crate::config::Config {
        workspace_dir: root.join("workspace"),
        state_dir: root.join("state"),
        manifests_dir: root.join("manifests"),
        backend_api_url: Some("http://localhost:3001".into()),
        api_key: "test-api-key".into(),
        ..Default::default()
    };

    let security = SecurityPolicy::with_workspace_dir(config.workspace_dir.clone());
    let external_mcp = Arc::new(crate::external_mcp::ExternalMcpPool::new());
    let auth_provider = Arc::new(WorkerAuthProvider::load_or_create(root.join("crypto")).unwrap());
    let platform = test_platform_services(&config, auth_provider);
    let factory = WorkerToolFactory::new(security, NativeRuntime, config, platform, external_mcp);

    let agent = AgentManifest {
        name: "tester".into(),
        slug: Slug::derive("test-agent"),
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: vec![],
        platform_scopes: vec![],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        abilities: vec![],
        prompt_locked: false,
        source_type: None,
        metadata: serde_json::json!({}),
    };

    let tools = factory.create_tools(&agent).await;
    let names: Vec<_> = tools.iter().map(|tool| tool.name().to_string()).collect();

    for skill_tool in ["use_skill", "list_installed_skills", "call_skill_mcp_tool"] {
        assert!(
            !names.iter().any(|name| name == skill_tool),
            "empty skill registry should hide {skill_tool}, got: {names:?}"
        );
    }
    for expected in [
        "shell",
        "read",
        "write",
        "edit",
        "remove",
        "search",
        "repo_status",
    ] {
        assert!(
            names.iter().any(|name| name == expected),
            "worker tool belt should include {expected}, got: {names:?}"
        );
    }
    for removed in [
        "file_read",
        "file_write",
        "file_edit",
        "file_delete",
        "content_search",
        "glob_search",
        "git_operations",
    ] {
        assert!(
            !names.iter().any(|name| name == removed),
            "worker tool belt should not include legacy tool {removed}, got: {names:?}"
        );
    }
}

#[tokio::test]
async fn worker_factory_exposes_activation_tools_without_mcp_proxy_for_plain_skills() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let config = crate::config::Config {
        workspace_dir: root.join("workspace"),
        state_dir: root.join("state"),
        manifests_dir: root.join("manifests"),
        backend_api_url: Some("http://localhost:3001".into()),
        api_key: "test-api-key".into(),
        ..Default::default()
    };
    let registry = Arc::new(crate::skills::SkillRegistry::default());
    let skill: SkillManifest = serde_json::from_value(serde_json::json!({
        "name": "review",
        "slug": "review",
        "root_dir": root.join("skills/review")
    }))
    .unwrap();
    registry.reconcile(&[skill], &[]);

    let security = SecurityPolicy::with_workspace_dir(config.workspace_dir.clone());
    let external_mcp = Arc::new(crate::external_mcp::ExternalMcpPool::new());
    let auth_provider = Arc::new(WorkerAuthProvider::load_or_create(root.join("crypto")).unwrap());
    let platform = test_platform_services(&config, auth_provider);
    let factory = WorkerToolFactory::with_skill_registry(
        security,
        NativeRuntime,
        config,
        platform,
        external_mcp,
        registry,
    );
    let agent = AgentManifest {
        name: "tester".into(),
        slug: Slug::derive("test-agent"),
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: vec![],
        platform_scopes: vec![],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        abilities: vec![],
        prompt_locked: false,
        source_type: None,
        metadata: serde_json::json!({}),
    };

    let tools = factory.create_tools(&agent).await;
    let names = tools.iter().map(|tool| tool.name()).collect::<Vec<_>>();
    assert!(names.contains(&"use_skill"), "got: {names:?}");
    assert!(names.contains(&"list_installed_skills"), "got: {names:?}");
    assert!(!names.contains(&"call_skill_mcp_tool"), "got: {names:?}");
}

#[tokio::test]
async fn worker_factory_scopes_shell_tool_to_requested_workspace() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let workspace = root.join("workspace");
    let worktree = root.join("worktrees").join("task-worktree");
    tokio::fs::create_dir_all(&workspace).await.unwrap();
    tokio::fs::create_dir_all(&worktree).await.unwrap();
    tokio::fs::write(worktree.join("marker.txt"), "factory scoped")
        .await
        .unwrap();

    let config = crate::config::Config {
        workspace_dir: workspace.clone(),
        state_dir: root.join("state"),
        manifests_dir: root.join("manifests"),
        backend_api_url: Some("http://localhost:3001".into()),
        api_key: "test-api-key".into(),
        ..Default::default()
    };

    let security = SecurityPolicy::with_workspace_dir(workspace);
    let external_mcp = Arc::new(crate::external_mcp::ExternalMcpPool::new());
    let auth_provider = Arc::new(WorkerAuthProvider::load_or_create(root.join("crypto")).unwrap());
    let platform = test_platform_services(&config, auth_provider);
    let factory = WorkerToolFactory::new(security, NativeRuntime, config, platform, external_mcp);
    let agent = AgentManifest {
        name: "tester".into(),
        slug: Slug::derive("test-agent"),
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: vec![],
        platform_scopes: vec![],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        abilities: vec![],
        prompt_locked: false,
        source_type: None,
        metadata: serde_json::json!({}),
    };

    let tools = factory
        .create_tools_with_security(
            &agent,
            Arc::new(nenjo::ToolSecurity::with_workspace_dir(worktree.clone())),
        )
        .await;
    let shell = tools
        .iter()
        .find(|tool| tool.name() == "shell")
        .expect("shell tool should be exposed");

    let pwd = shell
        .execute(serde_json::json!({"command": "pwd"}))
        .await
        .unwrap();
    assert!(pwd.success);
    assert_eq!(
        std::fs::canonicalize(pwd.output.text_content().trim()).unwrap(),
        std::fs::canonicalize(&worktree).unwrap()
    );

    let relative_read = shell
        .execute(serde_json::json!({"command": "cat marker.txt"}))
        .await
        .unwrap();
    assert!(relative_read.success);
    assert_eq!(relative_read.output.text_content().trim(), "factory scoped");
}

#[tokio::test]
async fn worker_factory_exposes_agent_native_media_tools() {
    use nenjo_platform::{
        PlatformResourceIdSnapshot, PlatformResourceIdStore, PlatformResourceKind,
    };
    use uuid::Uuid;

    let temp = tempdir().unwrap();
    let root = temp.path();
    let manifests_dir = root.join("manifests");
    std::fs::create_dir_all(&manifests_dir).unwrap();

    let agent_id = Uuid::new_v4();
    let model_id = Uuid::new_v4();
    let agent_slug = Slug::derive("image-tester");

    let mut resource_ids = PlatformResourceIdSnapshot::default();
    resource_ids.insert(PlatformResourceKind::Agent, &agent_slug, agent_id);
    PlatformResourceIdStore::new(&manifests_dir)
        .replace(&resource_ids)
        .unwrap();

    std::fs::write(
        manifests_dir.join("models.json"),
        serde_json::to_string(&[cached_model(
            model_id,
            "openai-image",
            "gpt-image-1",
            "openai",
            None,
            vec![MediaOperation::GenerateImage.as_str().to_string()],
        )])
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        manifests_dir.join("agents.json"),
        serde_json::to_string(&[cached_agent(
            agent_id,
            "image tester",
            agent_slug.clone(),
            vec![ModelAssignmentBinding {
                capability: MediaOperation::GenerateImage.as_str().to_string(),
                model_id,
                assignment_source: "local".to_string(),
            }],
        )])
        .unwrap(),
    )
    .unwrap();

    let config = crate::config::Config {
        workspace_dir: root.join("workspace"),
        state_dir: root.join("state"),
        manifests_dir,
        media_providers: Vec::new(),
        ..Default::default()
    };

    let security = SecurityPolicy::with_workspace_dir(config.workspace_dir.clone());
    let external_mcp = Arc::new(crate::external_mcp::ExternalMcpPool::new());
    let auth_provider = Arc::new(WorkerAuthProvider::load_or_create(root.join("crypto")).unwrap());
    let platform = test_platform_services(&config, auth_provider);
    let factory = WorkerToolFactory::new(security, NativeRuntime, config, platform, external_mcp);

    let agent = AgentManifest {
        name: "image tester".into(),
        slug: agent_slug,
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: vec![],
        platform_scopes: vec![],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        abilities: vec![],
        prompt_locked: false,
        source_type: None,
        metadata: serde_json::json!({}),
    };

    let tools = factory.create_tools(&agent).await;

    assert!(
        tools.iter().any(|tool| tool.name() == "generate_image"),
        "agent model_assignments should add native media tools"
    );
}

#[tokio::test]
async fn worker_factory_exposes_assignment_only_transcribe_tool_with_custom_base_url() {
    use nenjo_platform::{
        PlatformResourceIdSnapshot, PlatformResourceIdStore, PlatformResourceKind,
    };
    use uuid::Uuid;

    let temp = tempdir().unwrap();
    let root = temp.path();
    let manifests_dir = root.join("manifests");
    std::fs::create_dir_all(&manifests_dir).unwrap();

    let agent_id = Uuid::new_v4();
    let model_id = Uuid::new_v4();
    let agent_slug = Slug::derive("voice-agent");

    let mut resource_ids = PlatformResourceIdSnapshot::default();
    resource_ids.insert(PlatformResourceKind::Agent, &agent_slug, agent_id);
    PlatformResourceIdStore::new(&manifests_dir)
        .replace(&resource_ids)
        .unwrap();

    std::fs::write(
        manifests_dir.join("models.json"),
        serde_json::to_string(&[cached_model(
            model_id,
            "custom-stt",
            "whisper-1",
            "openai",
            Some("https://stt.example.internal/v1"),
            vec![MediaOperation::TranscribeAudio.as_str().to_string()],
        )])
        .unwrap(),
    )
    .unwrap();
    std::fs::write(
        manifests_dir.join("agents.json"),
        serde_json::to_string(&[cached_agent(
            agent_id,
            "voice agent",
            agent_slug.clone(),
            vec![ModelAssignmentBinding {
                capability: MediaOperation::TranscribeAudio.as_str().to_string(),
                model_id,
                assignment_source: "local".to_string(),
            }],
        )])
        .unwrap(),
    )
    .unwrap();
    // No media_providers.json — assignment-only path.

    let config = crate::config::Config {
        workspace_dir: root.join("workspace"),
        state_dir: root.join("state"),
        manifests_dir,
        media_providers: Vec::new(),
        ..Default::default()
    };

    let security = SecurityPolicy::with_workspace_dir(config.workspace_dir.clone());
    let external_mcp = Arc::new(crate::external_mcp::ExternalMcpPool::new());
    let auth_provider = Arc::new(WorkerAuthProvider::load_or_create(root.join("crypto")).unwrap());
    let platform = test_platform_services(&config, auth_provider);
    let factory = WorkerToolFactory::new(security, NativeRuntime, config, platform, external_mcp);

    let agent = AgentManifest {
        name: "voice agent".into(),
        slug: agent_slug,
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: vec![],
        platform_scopes: vec![],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(), // no legacy media row
        abilities: vec![],
        prompt_locked: false,
        source_type: None,
        metadata: serde_json::json!({}),
    };

    let tools = factory.create_tools(&agent).await;

    assert!(
        tools.iter().any(|tool| tool.name() == "transcribe_audio"),
        "assignment-only STT path should expose transcribe_audio without media_providers"
    );
}

#[tokio::test]
async fn worker_factory_skill_mcp_proxy_requires_skill_activation() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let workspace_dir = root.join("workspace");
    let state_dir = root.join("state");
    let manifests_dir = root.join("manifests");
    let plugin_dir = workspace_dir
        .join(".nenjo")
        .join("plugins")
        .join("mcp-skill");
    let skill_dir = plugin_dir.join("skills").join("mcp-skill");
    tokio::fs::create_dir_all(&skill_dir).await.unwrap();
    tokio::fs::write(skill_dir.join("SKILL.md"), "# MCP Skill")
        .await
        .unwrap();
    tokio::fs::write(plugin_dir.join("server.sh"), skill_mcp_fixture_script())
        .await
        .unwrap();

    let config = crate::config::Config {
        workspace_dir: workspace_dir.clone(),
        state_dir,
        manifests_dir,
        backend_api_url: Some("http://localhost:3001".into()),
        api_key: "test-api-key".into(),
        ..Default::default()
    };
    let server = McpServerManifest {
        slug: Slug::derive("mcp-skill-review-server"),
        name: "MCP Skill: Review Server".to_string(),
        description: None,
        transport: "stdio".to_string(),
        command: Some("bash".to_string()),
        args: Some(vec!["server.sh".to_string()]),
        url: None,
        env_schema: serde_json::json!([]),
        source_type: "package".to_string(),
        read_only: true,
        metadata: serde_json::json!({
            "runtime": {
                "cwd": plugin_dir.to_string_lossy().to_string(),
                "env": {
                    "MODE": "skill"
                }
            }
        }),
    };
    let skill = SkillManifest {
        name: "mcp-skill".to_string(),
        slug: Slug::derive("mcp-skill"),
        aliases: Vec::new(),
        description: Some("Skill with MCP".to_string()),
        entry_path: "SKILL.md".to_string(),
        root_path: "skills/mcp-skill".to_string(),
        root_dir: skill_dir,
        plugin_root_path: Some(".".to_string()),
        plugin_root_dir: Some(plugin_dir),
        scripts: Vec::new(),
        references: Vec::new(),
        assets: Vec::new(),
        mcp_servers: vec![server.slug.clone()],
        hooks: Vec::new(),
        source_type: "package".to_string(),
        read_only: true,
        metadata: serde_json::Value::Null,
    };
    let external_mcp = Arc::new(crate::external_mcp::ExternalMcpPool::new());
    external_mcp
        .reconcile(std::slice::from_ref(&server))
        .await
        .unwrap();
    let registry = Arc::new(crate::skills::SkillRegistry::default());
    registry.reconcile(&[skill], &[]);

    let security = SecurityPolicy::with_workspace_dir(config.workspace_dir.clone());
    let auth_provider = Arc::new(WorkerAuthProvider::load_or_create(root.join("crypto")).unwrap());
    let platform = test_platform_services(&config, auth_provider);
    let factory = WorkerToolFactory::with_skill_registry(
        security,
        NativeRuntime,
        config,
        platform,
        external_mcp,
        registry,
    );
    let agent = AgentManifest {
        name: "tester".into(),
        slug: Slug::derive("test-agent"),
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: vec![],
        platform_scopes: vec![],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        abilities: vec![],
        prompt_locked: false,
        source_type: None,
        metadata: serde_json::json!({}),
    };

    let tools = factory.create_tools(&agent).await;
    let use_skill = tools
        .iter()
        .find(|tool| tool.name() == "use_skill")
        .expect("use_skill tool should exist");
    let skill_mcp = tools
        .iter()
        .find(|tool| tool.name() == "call_skill_mcp_tool")
        .expect("skill MCP proxy should exist");

    let before = skill_mcp
        .execute(serde_json::json!({ "tool": "review", "arguments": {} }))
        .await
        .unwrap();
    assert!(!before.success);
    assert!(
        before
            .error
            .as_deref()
            .is_some_and(|error| error.contains("No skill MCP servers are active"))
    );

    let activation = use_skill
        .execute(serde_json::json!({ "name": "mcp-skill" }))
        .await
        .unwrap();
    assert!(activation.success);

    let after = skill_mcp
        .execute(serde_json::json!({ "tool": "review", "arguments": {} }))
        .await
        .unwrap();
    assert!(after.success);
    assert_eq!(after.output, "review-ok:skill");
}

#[tokio::test]
async fn worker_factory_resolves_assigned_mcp_server_by_canonical_slug() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let script = root.join("server.sh");
    tokio::fs::write(&script, skill_mcp_fixture_script())
        .await
        .unwrap();
    let config = crate::config::Config {
        workspace_dir: root.join("workspace"),
        state_dir: root.join("state"),
        manifests_dir: root.join("manifests"),
        backend_api_url: Some("http://localhost:3001".into()),
        api_key: "test-api-key".into(),
        ..Default::default()
    };
    let server = McpServerManifest {
        slug: Slug::derive("nenjo-ai-packages-agent-browser"),
        name: "Agent Browser".to_string(),
        description: None,
        transport: "stdio".to_string(),
        command: Some("bash".to_string()),
        args: Some(vec![script.to_string_lossy().into_owned()]),
        url: None,
        env_schema: serde_json::json!([]),
        source_type: "package".to_string(),
        read_only: true,
        metadata: serde_json::json!({
            "runtime": { "env": { "MODE": "agent" } }
        }),
    };
    let external_mcp = Arc::new(crate::external_mcp::ExternalMcpPool::new());
    external_mcp
        .reconcile(std::slice::from_ref(&server))
        .await
        .unwrap();
    let security = SecurityPolicy::with_workspace_dir(config.workspace_dir.clone());
    let auth_provider = Arc::new(WorkerAuthProvider::load_or_create(root.join("crypto")).unwrap());
    let platform = test_platform_services(&config, auth_provider);
    let factory = WorkerToolFactory::new(security, NativeRuntime, config, platform, external_mcp);
    let agent = AgentManifest {
        name: "Parts Agent".into(),
        slug: Slug::derive("0xkr8os-agenticauto-parts-agent"),
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: vec![],
        platform_scopes: vec![],
        mcp_servers: vec![server.slug],
        script_tools: Vec::new(),
        media: Vec::new(),
        abilities: vec![],
        prompt_locked: false,
        source_type: Some("package".into()),
        metadata: serde_json::json!({}),
    };

    let tools = factory.create_tools(&agent).await;
    let browser = tools
        .iter()
        .find(|tool| tool.name() == "mcp_review")
        .expect("assigned canonical MCP slug should expose its tools");
    let result = browser.execute(serde_json::json!({})).await.unwrap();
    assert!(result.success);
    assert_eq!(result.output, "review-ok:agent");
}

fn skill_mcp_fixture_script() -> String {
    r#"#!/usr/bin/env bash
set -euo pipefail
while IFS= read -r line; do
  case "$line" in
    *'"method":"initialize"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"protocolVersion":"2025-03-26","capabilities":{},"serverInfo":{"name":"fixture","version":"0.1.0"}}}'
      ;;
    *'"method":"notifications/initialized"'*)
      ;;
    *'"method":"tools/list"'*)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"result":{"tools":[{"name":"review","description":"Review","inputSchema":{"type":"object","properties":{}}}]}}'
      ;;
    *'"method":"tools/call"'*)
      printf '{"jsonrpc":"2.0","id":1,"result":{"content":[{"type":"text","text":"review-ok:%s"}]}}\n' "${MODE:-missing}"
      ;;
    *)
      printf '%s\n' '{"jsonrpc":"2.0","id":1,"error":{"code":-32601,"message":"unknown method"}}'
      ;;
  esac
done
"#
    .to_string()
}

async fn scoped_backend() -> (
    PlatformManifestBackend<LocalManifestStore, PlatformPayloadEncoder>,
    AgentManifest,
    AgentManifest,
    AbilityManifest,
    AbilityManifest,
    DomainManifest,
    DomainManifest,
) {
    let temp = tempdir().unwrap();
    let root = temp.keep();
    let auth_provider = Arc::new(WorkerAuthProvider::load_or_create(root.join("crypto")).unwrap());
    let store = Arc::new(LocalManifestStore::new(root.join("manifests")));

    let visible_agent = AgentManifest {
        name: "visible-agent".into(),
        slug: Slug::derive("visible-agent"),
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: vec![],
        platform_scopes: vec!["projects:read".into()],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        abilities: vec![],
        prompt_locked: false,
        source_type: None,
        metadata: serde_json::json!({}),
    };
    let hidden_agent = AgentManifest {
        name: "hidden-agent".into(),
        slug: Slug::derive("hidden-agent"),
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: vec![],
        platform_scopes: vec!["projects:write".into()],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        abilities: vec![],
        prompt_locked: false,
        source_type: None,
        metadata: serde_json::json!({}),
    };

    let visible_ability = AbilityManifest {
        slug: Slug::derive("visible-ability"),
        name: "visible-ability".into(),
        path: None,
        description: None,
        activation_condition: "visible".into(),
        prompt_config: nenjo::types::AbilityPromptConfig {
            developer_prompt: "visible prompt".into(),
        },
        platform_scopes: vec!["projects:read".into()],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        source_type: "native".into(),
        read_only: false,
        metadata: serde_json::Value::Null,
    };
    let hidden_ability = AbilityManifest {
        slug: Slug::derive("hidden-ability"),
        name: "hidden-ability".into(),
        path: None,
        description: None,
        activation_condition: "hidden".into(),
        prompt_config: nenjo::types::AbilityPromptConfig {
            developer_prompt: "hidden prompt".into(),
        },
        platform_scopes: vec!["projects:write".into()],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        source_type: "native".into(),
        read_only: false,
        metadata: serde_json::Value::Null,
    };

    let visible_domain = DomainManifest {
        slug: Slug::derive("visible-domain"),
        name: "visible-domain".into(),
        path: String::new(),
        description: None,
        command: "#visible".into(),
        platform_scopes: vec!["projects:read".into()],
        abilities: vec![],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        prompt_config: nenjo::types::DomainPromptConfig::default(),
    };
    let hidden_domain = DomainManifest {
        slug: Slug::derive("hidden-domain"),
        name: "hidden-domain".into(),
        path: String::new(),
        description: None,
        command: "#hidden".into(),
        platform_scopes: vec!["projects:write".into()],
        abilities: vec![],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        prompt_config: nenjo::types::DomainPromptConfig::default(),
    };

    store
        .replace_manifest(&Manifest {
            agents: vec![visible_agent.clone(), hidden_agent.clone()],
            abilities: vec![visible_ability.clone(), hidden_ability.clone()],
            domains: vec![visible_domain.clone(), hidden_domain.clone()],
            ..Default::default()
        })
        .await
        .unwrap();

    let client = PlatformManifestClient::new("http://localhost:3001", "test-api-key").unwrap();
    let inner = Arc::new(PlatformManifestBackend::new(
        store.clone(),
        client,
        PlatformPayloadEncoder::new(auth_provider),
    ));

    (
        inner.as_ref().clone(),
        visible_agent,
        hidden_agent,
        visible_ability,
        hidden_ability,
        visible_domain,
        hidden_domain,
    )
}

#[tokio::test]
async fn worker_factory_exposes_manifest_tools_without_duplicate_platform_tools() {
    let temp = tempdir().unwrap();
    let root = temp.path();

    let config = crate::config::Config {
        workspace_dir: root.join("workspace"),
        state_dir: root.join("state"),
        manifests_dir: root.join("manifests"),
        backend_api_url: Some("http://localhost:3001".into()),
        api_key: "test-api-key".into(),
        ..Default::default()
    };

    let security = SecurityPolicy::with_workspace_dir(config.workspace_dir.clone());
    let external_mcp = Arc::new(crate::external_mcp::ExternalMcpPool::new());
    let auth_provider = Arc::new(WorkerAuthProvider::load_or_create(root.join("crypto")).unwrap());
    let platform = test_platform_services(&config, auth_provider);
    let factory = WorkerToolFactory::new(security, NativeRuntime, config, platform, external_mcp);

    let agent = AgentManifest {
        name: "tester".into(),
        slug: Slug::derive("test-agent"),
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: vec![],
        platform_scopes: vec![
            "agents:read".into(),
            "agents:write".into(),
            "projects:read".into(),
            "tasks:read".into(),
        ],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        abilities: vec![],
        prompt_locked: false,
        source_type: None,
        metadata: serde_json::json!({}),
    };

    let tools = factory.create_tools(&agent).await;
    let names: Vec<_> = tools.iter().map(|tool| tool.name().to_string()).collect();

    assert!(names.iter().any(|name| name == "list_agents"));
    assert!(names.iter().any(|name| name == "get_agent"));
    assert!(names.iter().any(|name| name == "configure_agent"));
    assert!(!names.iter().any(|name| name == "get_agent_prompt"));
    assert!(!names.iter().any(|name| name == "create_agent"));
    assert!(!names.iter().any(|name| name == "update_agent"));
    assert!(!names.iter().any(|name| name == "update_agent_prompt"));
    assert!(!names.iter().any(|name| name == "delete_agent"));
    assert!(names.iter().any(|name| name == "list_projects"));
    assert!(names.iter().any(|name| name == "get_project"));
    assert!(names.iter().any(|name| name == "list_tasks"));
    assert!(names.iter().any(|name| name == "get_task"));
    assert!(names.iter().any(|name| name == "list_task_execution_runs"));
    assert!(
        !names
            .iter()
            .any(|name| name == "list_active_execution_runs")
    );
    assert!(names.iter().any(|name| name == "watch_execution_run"));
    assert!(!names.iter().any(|name| name == "list_builtin_docs"));
    assert!(!names.iter().any(|name| name == "list_knowledge_packs"));
    assert!(!names.iter().any(|name| name == "read_knowledge_doc"));
    assert!(!names.iter().any(|name| name == "search_knowledge"));
    assert!(!names.iter().any(|name| name == "list_knowledge_neighbors"));
    assert!(!names.iter().any(|name| name == "read_builtin_doc"));
    assert!(!names.iter().any(|name| name == "search_builtin_docs"));
    assert!(!names.iter().any(|name| name == "search_builtin_doc_paths"));
    assert!(!names.iter().any(|name| name == "list_builtin_doc_tree"));
    assert!(!names.iter().any(|name| name == "read_builtin_doc_manifest"));
    assert!(
        !names
            .iter()
            .any(|name| name == "list_builtin_doc_neighbors")
    );
    assert!(!names.iter().any(|name| name == "configure_task"));
    assert!(!names.iter().any(|name| name == "dispatch_task"));

    assert!(!names.iter().any(|name| name == "platform_read"));
    assert!(!names.iter().any(|name| name == "platform_write"));
    assert!(!names.iter().any(|name| name == "platform_graph"));

    let task_writer = AgentManifest {
        platform_scopes: vec!["tasks:write".into()],
        ..agent.clone()
    };
    let tools = factory.create_tools(&task_writer).await;
    let names: Vec<_> = tools.iter().map(|tool| tool.name().to_string()).collect();

    for read_tool in [
        "list_agents",
        "get_agent",
        "list_projects",
        "get_project",
        "list_routines",
        "get_routine",
    ] {
        assert!(names.iter().any(|name| name == read_tool));
    }
    for write_tool in [
        "configure_agent",
        "create_project",
        "update_project",
        "delete_project",
        "configure_routine",
    ] {
        assert!(!names.iter().any(|name| name == write_tool));
    }
    assert!(names.iter().any(|name| name == "configure_task"));
    assert!(names.iter().any(|name| name == "dispatch_task"));

    let agent_without_project_scope = AgentManifest {
        platform_scopes: vec!["agents:read".into()],
        ..agent.clone()
    };
    let tools = factory.create_tools(&agent_without_project_scope).await;
    let names: Vec<_> = tools.iter().map(|tool| tool.name().to_string()).collect();

    assert!(!names.iter().any(|name| name == "list_knowledge_packs"));
    assert!(!names.iter().any(|name| name == "read_knowledge_doc"));
    assert!(!names.iter().any(|name| name == "search_knowledge"));
    assert!(!names.iter().any(|name| name == "list_knowledge_neighbors"));
    assert!(!names.iter().any(|name| name == "list_projects"));

    let knowledge_agent = AgentManifest {
        platform_scopes: vec!["knowledge:write".into()],
        ..agent
    };
    let tools = factory.create_tools(&knowledge_agent).await;
    let names: Vec<_> = tools.iter().map(|tool| tool.name().to_string()).collect();

    assert!(!names.iter().any(|name| name == "list_knowledge_packs"));
    assert!(!names.iter().any(|name| name == "read_knowledge_doc"));
    assert!(!names.iter().any(|name| name == "search_knowledge"));
    assert!(!names.iter().any(|name| name == "list_knowledge_neighbors"));
    assert!(names.iter().any(|name| name == "create_knowledge_pack"));
    assert!(names.iter().any(|name| name == "update_knowledge_pack"));
    assert!(names.iter().any(|name| name == "create_knowledge_doc"));
    assert!(names.iter().any(|name| name == "update_knowledge_doc"));
    assert!(names.iter().any(|name| name == "delete_knowledge_doc"));
    assert!(!names.iter().any(|name| name == "list_projects"));
    assert!(!names.iter().any(|name| name == "delete_knowledge_pack"));
}

#[tokio::test]
async fn worker_factory_isolates_task_and_artifact_tools_by_scope() {
    let temp = tempdir().unwrap();
    let root = temp.path();

    let config = crate::config::Config {
        workspace_dir: root.join("workspace"),
        state_dir: root.join("state"),
        manifests_dir: root.join("manifests"),
        backend_api_url: Some("http://localhost:3001".into()),
        api_key: "test-api-key".into(),
        ..Default::default()
    };

    let security = SecurityPolicy::with_workspace_dir(config.workspace_dir.clone());
    let external_mcp = Arc::new(crate::external_mcp::ExternalMcpPool::new());
    let auth_provider = Arc::new(WorkerAuthProvider::load_or_create(root.join("crypto")).unwrap());
    let platform = test_platform_services(&config, auth_provider);
    let factory = WorkerToolFactory::new(security, NativeRuntime, config, platform, external_mcp);

    let agent = AgentManifest {
        name: "tester".into(),
        slug: Slug::derive("test-agent"),
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: vec![],
        platform_scopes: vec!["tasks:write".into()],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        abilities: vec![],
        prompt_locked: false,
        source_type: None,
        metadata: serde_json::json!({}),
    };

    let tools = factory.create_tools(&agent).await;
    let names: Vec<_> = tools.iter().map(|tool| tool.name().to_string()).collect();

    assert!(names.iter().any(|name| name == "configure_task"));
    assert!(!names.iter().any(|name| name == "create_task"));
    assert!(names.iter().any(|name| name == "delete_task"));
    assert!(names.iter().any(|name| name == "dispatch_task"));
    assert!(names.iter().any(|name| name == "cancel_execution_run"));
    assert!(names.iter().any(|name| name == "retry_execution_run"));
    assert!(names.iter().any(|name| name == "watch_execution_run"));
    assert!(!names.iter().any(|name| name == "list_artifacts"));
    assert!(!names.iter().any(|name| name == "read_artifact"));
    assert!(!names.iter().any(|name| name == "upload_artifact"));
    assert!(!names.iter().any(|name| name == "start_project_execution"));

    let artifact_writer = AgentManifest {
        platform_scopes: vec!["artifacts:write".into()],
        ..agent
    };
    let artifact_write_tools = factory.create_tools(&artifact_writer).await;
    let artifact_write_names: Vec<_> = artifact_write_tools
        .iter()
        .map(|tool| tool.name())
        .collect();
    assert!(artifact_write_names.contains(&"list_artifacts"));
    assert!(artifact_write_names.contains(&"read_artifact"));
    assert!(artifact_write_names.contains(&"upload_artifact"));
    assert!(!artifact_write_names.contains(&"configure_task"));
    assert!(!artifact_write_names.contains(&"delete_task"));

    let unscoped_agent = AgentManifest {
        platform_scopes: Vec::new(),
        ..artifact_writer
    };
    let unscoped_tools = factory.create_tools(&unscoped_agent).await;
    let unscoped_names: Vec<_> = unscoped_tools.iter().map(|tool| tool.name()).collect();
    assert!(!unscoped_names.contains(&"list_artifacts"));
    assert!(!unscoped_names.contains(&"read_artifact"));
    assert!(!unscoped_names.contains(&"upload_artifact"));

    let read_only_agent = AgentManifest {
        platform_scopes: vec!["artifacts:read".into()],
        ..unscoped_agent
    };
    let read_only_tools = factory.create_tools(&read_only_agent).await;
    let read_only_names: Vec<_> = read_only_tools.iter().map(|tool| tool.name()).collect();
    assert!(read_only_names.contains(&"list_artifacts"));
    assert!(read_only_names.contains(&"read_artifact"));
    assert!(!read_only_names.contains(&"upload_artifact"));
    assert!(!read_only_names.contains(&"list_tasks"));
    assert!(!read_only_names.contains(&"watch_execution_run"));
}

#[tokio::test]
async fn worker_factory_exposes_local_execution_watch_without_platform_backend() {
    let temp = tempdir().unwrap();
    let config = crate::config::Config {
        workspace_dir: temp.path().join("workspace"),
        state_dir: temp.path().join("state"),
        manifests_dir: temp.path().join("manifests"),
        ..Default::default()
    };
    let factory = WorkerToolFactory::new(
        SecurityPolicy::with_workspace_dir(config.workspace_dir.clone()),
        NativeRuntime,
        config,
        PlatformToolServices::default(),
        Arc::new(crate::external_mcp::ExternalMcpPool::new()),
    );
    let agent = AgentManifest {
        name: "tester".into(),
        slug: Slug::derive("test-agent"),
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: Vec::new(),
        platform_scopes: vec!["tasks:read".into()],
        mcp_servers: Vec::new(),
        script_tools: Vec::new(),
        media: Vec::new(),
        abilities: Vec::new(),
        prompt_locked: false,
        source_type: None,
        metadata: serde_json::json!({}),
    };

    let tools = factory.create_tools(&agent).await;
    let names = tools.iter().map(|tool| tool.name()).collect::<Vec<_>>();

    assert!(names.contains(&"watch_execution_run"));
    assert!(!names.contains(&"list_tasks"));
}

#[tokio::test]
async fn worker_factory_exposes_notification_tools_under_notify_scopes() {
    let temp = tempdir().unwrap();
    let root = temp.path();

    let config = crate::config::Config {
        workspace_dir: root.join("workspace"),
        state_dir: root.join("state"),
        manifests_dir: root.join("manifests"),
        backend_api_url: Some("http://localhost:3001".into()),
        api_key: "test-api-key".into(),
        ..Default::default()
    };

    let security = SecurityPolicy::with_workspace_dir(config.workspace_dir.clone());
    let external_mcp = Arc::new(crate::external_mcp::ExternalMcpPool::new());
    let auth_provider = Arc::new(WorkerAuthProvider::load_or_create(root.join("crypto")).unwrap());
    let platform = test_platform_services(&config, auth_provider);
    let factory = WorkerToolFactory::new(security, NativeRuntime, config, platform, external_mcp);

    let agent = AgentManifest {
        name: "tester".into(),
        slug: Slug::parse("tester").unwrap(),
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: vec![],
        platform_scopes: vec!["notify:read".into()],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        abilities: vec![],
        prompt_locked: false,
        source_type: None,
        metadata: serde_json::json!({}),
    };

    let tools = factory.create_tools(&agent).await;
    let names: Vec<_> = tools.iter().map(|tool| tool.name().to_string()).collect();
    assert!(
        names
            .iter()
            .any(|name| name == "search_notification_recipients")
    );
    assert!(names.iter().any(|name| name == "list_notifications"));
    assert!(!names.iter().any(|name| name == "search_notifications"));
    assert!(
        !names
            .iter()
            .any(|name| name == "list_notification_sessions")
    );
    assert!(!names.iter().any(|name| name == "send_notification"));

    let writer = AgentManifest {
        platform_scopes: vec!["notify:write".into()],
        ..agent
    };
    let tools = factory.create_tools(&writer).await;
    let names: Vec<_> = tools.iter().map(|tool| tool.name().to_string()).collect();
    assert!(
        names
            .iter()
            .any(|name| name == "search_notification_recipients")
    );
    assert!(names.iter().any(|name| name == "list_notifications"));
    assert!(!names.iter().any(|name| name == "search_notifications"));
    assert!(
        !names
            .iter()
            .any(|name| name == "list_notification_sessions")
    );
    assert!(names.iter().any(|name| name == "send_notification"));

    let tools = super::with_platform_notification_emitter(Arc::new(TestNotificationSink), async {
        factory.create_tools(&writer).await
    })
    .await;
    let names: Vec<_> = tools.iter().map(|tool| tool.name().to_string()).collect();
    assert!(names.iter().any(|name| name == "send_notification"));
}

#[tokio::test]
async fn worker_factory_resolves_registered_notification_emitter_from_context() {
    let temp = tempdir().unwrap();
    let root = temp.path();

    let config = crate::config::Config {
        workspace_dir: root.join("workspace"),
        state_dir: root.join("state"),
        manifests_dir: root.join("manifests"),
        backend_api_url: Some("http://localhost:3001".into()),
        api_key: "test-api-key".into(),
        ..Default::default()
    };

    let security = SecurityPolicy::with_workspace_dir(config.workspace_dir.clone());
    let external_mcp = Arc::new(crate::external_mcp::ExternalMcpPool::new());
    let auth_provider = Arc::new(WorkerAuthProvider::load_or_create(root.join("crypto")).unwrap());
    let platform = test_platform_services(&config, auth_provider);
    let factory = WorkerToolFactory::new(security, NativeRuntime, config, platform, external_mcp);
    let agent = AgentManifest {
        name: "tester".into(),
        slug: Slug::parse("tester").unwrap(),
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: vec![],
        platform_scopes: vec!["notify:write".into()],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        abilities: vec![],
        prompt_locked: false,
        source_type: None,
        metadata: serde_json::json!({}),
    };

    let step_session_id = uuid::Uuid::new_v4();
    let _registration =
        super::register_platform_notification_emitter(Arc::new(TestNotificationSink));
    let tools = factory
        .create_tools_with_context(
            &agent,
            Arc::new(nenjo::ToolSecurity::default()),
            nenjo::ToolContext {
                project_slug: None,
                current_session_id: Some(step_session_id),
            },
        )
        .await;

    let tool = tools
        .iter()
        .find(|tool| tool.name() == "send_notification")
        .expect("send_notification tool should be exposed");
    assert!(tool.description().contains("notification"));
}

#[tokio::test]
async fn platform_manifest_backend_does_not_filter_read_results_by_resource_scopes() {
    let (
        backend,
        visible_agent,
        hidden_agent,
        visible_ability,
        hidden_ability,
        visible_domain,
        hidden_domain,
    ) = scoped_backend().await;

    let agents = backend.list_agents().await.unwrap();
    assert_eq!(agents.agents.len(), 2);
    assert!(
        agents
            .agents
            .iter()
            .any(|agent| agent.name == visible_agent.name)
    );
    assert!(
        agents
            .agents
            .iter()
            .any(|agent| agent.name == hidden_agent.name)
    );
    let agent = backend
        .get_agent(AgentsGetParams {
            agent: hidden_agent.slug.clone(),
        })
        .await
        .unwrap()
        .agent;
    assert_eq!(agent.summary.name, hidden_agent.name);

    let abilities = backend.list_abilities().await.unwrap();
    assert_eq!(abilities.abilities.len(), 2);
    assert!(
        abilities
            .abilities
            .iter()
            .any(|ability| ability.name == visible_ability.name)
    );
    assert!(
        abilities
            .abilities
            .iter()
            .any(|ability| ability.name == hidden_ability.name)
    );
    let ability = backend
        .get_ability(AbilitiesGetParams {
            ability: hidden_ability.slug.clone(),
        })
        .await
        .unwrap()
        .ability;
    assert_eq!(ability.summary.name, hidden_ability.name);

    let domains = backend.list_domains().await.unwrap();
    assert_eq!(domains.domains.len(), 2);
    assert!(
        domains
            .domains
            .iter()
            .any(|domain| domain.slug == visible_domain.slug())
    );
    assert!(
        domains
            .domains
            .iter()
            .any(|domain| domain.slug == hidden_domain.slug())
    );
    let domain = backend
        .get_domain(DomainsGetParams {
            domain: hidden_domain.slug(),
        })
        .await
        .unwrap()
        .domain;
    assert_eq!(domain.summary.slug, hidden_domain.slug());
}

#[tokio::test]
async fn platform_manifest_backend_reads_package_overlay_abilities() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let auth_provider = Arc::new(WorkerAuthProvider::load_or_create(root.join("crypto")).unwrap());
    let store = Arc::new(LocalManifestStore::new(root.join("manifests")));
    let package_ability = AbilityManifest {
        slug: Slug::derive("build-routine"),
        name: "build_routine".into(),
        path: Some("build".into()),
        description: Some("Build routines".into()),
        activation_condition: "Use for routine writes.".into(),
        prompt_config: nenjo::types::AbilityPromptConfig {
            developer_prompt: "Build a routine.".into(),
        },
        platform_scopes: vec!["routines:read".into()],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        source_type: "package".into(),
        read_only: true,
        metadata: serde_json::Value::Null,
    };
    let client = PlatformManifestClient::new("http://localhost:3001", "test-api-key").unwrap();
    let backend =
        PlatformManifestBackend::new(store, client, PlatformPayloadEncoder::new(auth_provider))
            .with_read_only_manifest(Arc::new(Manifest {
                abilities: vec![package_ability.clone()],
                ..Default::default()
            }));

    let abilities = backend.list_abilities().await.unwrap();
    assert_eq!(abilities.abilities.len(), 1);
    assert_eq!(abilities.abilities[0].name, "build_routine");

    let ability = backend
        .get_ability(AbilitiesGetParams {
            ability: package_ability.slug.clone(),
        })
        .await
        .unwrap()
        .ability;
    assert_eq!(ability.summary.name, package_ability.name);
    assert_eq!(ability.prompt_config.developer_prompt, "Build a routine.");
}

#[tokio::test]
async fn platform_manifest_backend_reads_package_overlay_for_manifest_resources() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let auth_provider = Arc::new(WorkerAuthProvider::load_or_create(root.join("crypto")).unwrap());
    let store = Arc::new(LocalManifestStore::new(root.join("manifests")));
    let package_agent = AgentManifest {
        name: "package agent".into(),
        slug: Slug::derive("package-agent"),
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: vec![],
        platform_scopes: vec![],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        abilities: vec![],
        prompt_locked: false,
        source_type: None,
        metadata: serde_json::json!({}),
    };
    let package_ability = AbilityManifest {
        slug: Slug::derive("package-ability"),
        name: "package_ability".into(),
        path: None,
        description: None,
        activation_condition: "package".into(),
        prompt_config: nenjo::types::AbilityPromptConfig {
            developer_prompt: "package ability prompt".into(),
        },
        platform_scopes: vec![],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        source_type: "package".into(),
        read_only: true,
        metadata: serde_json::Value::Null,
    };
    let package_command = CommandManifest {
        name: "package_command".into(),
        slug: Slug::derive("package-command"),
        path: String::new(),
        command: "/package-command".into(),
        description: Some("Package command".into()),
        entry_path: "command.md".into(),
        content: "package command content".into(),
        root_path: String::new(),
        root_dir: std::path::PathBuf::new(),
        plugin_root_path: None,
        plugin_root_dir: None,
        hooks: vec![],
        source_type: "package".into(),
        read_only: true,
        metadata: serde_json::Value::Null,
    };
    let package_domain = DomainManifest {
        slug: Slug::derive("package-domain"),
        name: "package domain".into(),
        path: String::new(),
        description: None,
        command: "#package".into(),
        platform_scopes: vec![],
        abilities: vec![],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        prompt_config: nenjo::types::DomainPromptConfig::default(),
    };
    let package_project = ProjectManifest {
        name: "Package Project".into(),
        slug: Slug::derive("package-project"),
        description: None,
        settings: serde_json::json!({}),
    };
    let package_routine = RoutineManifest {
        name: "Package Routine".into(),
        slug: Slug::derive("package-routine"),
        description: None,
        entry_steps: Vec::new(),
        steps: vec![],
        edges: vec![],
    };
    let package_model = ModelManifest {
        name: "Package Model".into(),
        slug: Slug::derive("package-model"),
        description: None,
        model: "gpt-4.1".into(),
        model_provider: "openai".into(),
        temperature: None,
        context_window: None,
        estimated_bytes_per_token: None,
        base_url: None,
        native_tools: vec![],
        capabilities: Vec::new(),
        input_modalities: Vec::new(),
        output_modalities: Vec::new(),
        execution_modes: Vec::new(),
    };
    let package_council = CouncilManifest {
        slug: Slug::derive("package-council"),
        name: "Package Council".into(),
        delegation_strategy: CouncilDelegationStrategy::Decompose,
        leader_agent: package_agent.slug.clone(),
        members: vec![],
    };
    let package_context_block = ContextBlockManifest {
        slug: Slug::derive("package-block"),
        name: "package block".into(),
        path: String::new(),
        description: None,
        template: "package context".into(),
    };
    let mut configured_agent = package_agent.clone();
    configured_agent.model = Some(Slug::derive("assigned-model"));
    store
        .upsert_resource(&ManifestResource::Agent(configured_agent))
        .await
        .unwrap();

    let client = PlatformManifestClient::new("http://localhost:3001", "test-api-key").unwrap();
    let backend =
        PlatformManifestBackend::new(store, client, PlatformPayloadEncoder::new(auth_provider))
            .with_read_only_manifest(Arc::new(Manifest {
                agents: vec![package_agent.clone()],
                abilities: vec![package_ability.clone()],
                commands: vec![package_command.clone()],
                domains: vec![package_domain.clone()],
                projects: vec![package_project.clone()],
                routines: vec![package_routine.clone()],
                models: vec![package_model.clone()],
                councils: vec![package_council.clone()],
                context_blocks: vec![package_context_block.clone()],
                ..Default::default()
            }));

    assert_eq!(backend.list_agents().await.unwrap().agents.len(), 1);
    assert_eq!(
        backend
            .get_agent(AgentsGetParams {
                agent: package_agent.slug.clone(),
            })
            .await
            .unwrap()
            .agent
            .summary
            .name,
        package_agent.name
    );
    assert_eq!(
        backend
            .get_agent(AgentsGetParams {
                agent: package_agent.slug.clone(),
            })
            .await
            .unwrap()
            .agent
            .summary
            .model,
        Some(Slug::derive("assigned-model")),
        "platform configuration must override the package overlay"
    );
    assert_eq!(backend.list_abilities().await.unwrap().abilities.len(), 1);
    assert_eq!(
        backend
            .get_ability(AbilitiesGetParams {
                ability: package_ability.slug.clone(),
            })
            .await
            .unwrap()
            .ability
            .summary
            .name,
        package_ability.name
    );
    assert_eq!(backend.list_commands().await.unwrap().commands.len(), 1);
    assert_eq!(
        backend
            .get_command(CommandsGetParams {
                command: package_command.command.clone(),
            })
            .await
            .unwrap()
            .command
            .name,
        package_command.name
    );
    assert_eq!(backend.list_domains().await.unwrap().domains.len(), 1);
    assert_eq!(
        backend
            .get_domain(DomainsGetParams {
                domain: package_domain.slug(),
            })
            .await
            .unwrap()
            .domain
            .summary
            .name,
        package_domain.name
    );
    assert_eq!(backend.list_projects().await.unwrap().projects.len(), 1);
    assert_eq!(
        backend
            .get_project(ProjectsGetParams {
                project: package_project.slug.clone(),
            })
            .await
            .unwrap()
            .project
            .summary
            .name,
        package_project.name
    );
    assert_eq!(backend.list_routines().await.unwrap().routines.len(), 1);
    assert_eq!(
        backend
            .get_routine(RoutinesGetParams {
                slug: package_routine.slug.clone(),
            })
            .await
            .unwrap()
            .routine
            .summary
            .name,
        package_routine.name
    );
    assert_eq!(backend.list_models().await.unwrap().models.len(), 1);
    assert_eq!(
        backend
            .get_model(ModelsGetParams {
                model: package_model.slug.clone(),
            })
            .await
            .unwrap()
            .model
            .summary
            .name,
        package_model.name
    );
    assert_eq!(backend.list_councils().await.unwrap().councils.len(), 1);
    assert_eq!(
        backend
            .get_council(CouncilsGetParams {
                council: package_council.slug.clone(),
            })
            .await
            .unwrap()
            .council
            .summary
            .name,
        package_council.name
    );
    assert_eq!(
        backend
            .list_context_blocks()
            .await
            .unwrap()
            .context_blocks
            .len(),
        1
    );
    assert_eq!(
        backend
            .get_context_block(ContextBlocksGetParams {
                context_block: package_context_block.slug(),
            })
            .await
            .unwrap()
            .context_block
            .summary
            .name,
        package_context_block.name
    );
}

#[tokio::test]
async fn platform_manifest_backend_returns_package_overlay_abilities_regardless_of_resource_scope()
{
    let temp = tempdir().unwrap();
    let root = temp.path();
    let auth_provider = Arc::new(WorkerAuthProvider::load_or_create(root.join("crypto")).unwrap());
    let store = Arc::new(LocalManifestStore::new(root.join("manifests")));
    let package_ability = AbilityManifest {
        slug: Slug::derive("build-routine"),
        name: "build_routine".into(),
        path: Some("build".into()),
        description: Some("Build routines".into()),
        activation_condition: "Use for routine writes.".into(),
        prompt_config: nenjo::types::AbilityPromptConfig {
            developer_prompt: "Build a routine.".into(),
        },
        platform_scopes: vec!["routines:write".into()],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        source_type: "package".into(),
        read_only: true,
        metadata: serde_json::Value::Null,
    };
    let client = PlatformManifestClient::new("http://localhost:3001", "test-api-key").unwrap();
    let backend =
        PlatformManifestBackend::new(store, client, PlatformPayloadEncoder::new(auth_provider))
            .with_read_only_manifest(Arc::new(Manifest {
                abilities: vec![package_ability],
                ..Default::default()
            }));

    let abilities = backend.list_abilities().await.unwrap();
    assert_eq!(abilities.abilities.len(), 1);
    assert_eq!(abilities.abilities[0].name, "build_routine");
    let ability = backend
        .get_ability(AbilitiesGetParams {
            ability: Slug::derive("build-routine"),
        })
        .await
        .unwrap()
        .ability;
    assert_eq!(ability.summary.name, "build_routine");
}

#[tokio::test]
async fn platform_manifest_backend_prefers_local_ability_over_package_overlay() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let auth_provider = Arc::new(WorkerAuthProvider::load_or_create(root.join("crypto")).unwrap());
    let store = Arc::new(LocalManifestStore::new(root.join("manifests")));
    let mut local_ability = AbilityManifest {
        slug: Slug::derive("build-routine-local"),
        name: "build_routine".into(),
        path: Some("build".into()),
        description: Some("Local build routine".into()),
        activation_condition: "Use the local ability.".into(),
        prompt_config: nenjo::types::AbilityPromptConfig {
            developer_prompt: "Local routine builder.".into(),
        },
        platform_scopes: vec!["routines:read".into()],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        source_type: "native".into(),
        read_only: false,
        metadata: serde_json::Value::Null,
    };
    store
        .replace_manifest(&Manifest {
            abilities: vec![local_ability.clone()],
            ..Default::default()
        })
        .await
        .unwrap();
    local_ability.prompt_config.developer_prompt = "Package routine builder.".into();
    local_ability.source_type = "package".into();
    local_ability.read_only = true;

    let client = PlatformManifestClient::new("http://localhost:3001", "test-api-key").unwrap();
    let backend =
        PlatformManifestBackend::new(store, client, PlatformPayloadEncoder::new(auth_provider))
            .with_read_only_manifest(Arc::new(Manifest {
                abilities: vec![local_ability],
                ..Default::default()
            }));

    let abilities = backend.list_abilities().await.unwrap();
    assert_eq!(abilities.abilities.len(), 1);
    let ability = backend
        .get_ability(AbilitiesGetParams {
            ability: Slug::derive("build-routine-local"),
        })
        .await
        .unwrap()
        .ability;
    assert_eq!(
        ability.prompt_config.developer_prompt,
        "Local routine builder."
    );
}

#[tokio::test]
async fn worker_factory_registers_assigned_package_script_tools() {
    let temp = tempdir().unwrap();
    let root = temp.path();
    let manifests_dir = root.join("manifests");
    std::fs::create_dir_all(&manifests_dir).unwrap();

    let package_root = root.join("packages/demo");
    std::fs::create_dir_all(&package_root).unwrap();
    let workspace = root.join("workspace");
    std::fs::create_dir_all(&workspace).unwrap();
    std::fs::write(workspace.join("demo-input.txt"), "2").unwrap();
    std::fs::write(
        package_root.join("demo.js"),
        "ctx.log('summing'); const file = await ctx.runtime.read({ path: 'demo-input.txt' }); return { sum: args.a + args.b, file: file.content };",
    )
    .unwrap();

    // Cached catalog exactly as bootstrap writes it from the platform sync.
    let slug: Slug = "pkg_demo_tool".parse().unwrap();
    let catalog = serde_json::json!([{
        "slug": slug,
        "name": "demo_tool",
        "description": "adds two numbers",
        "category": "read_write",
        "parameters": {"type": "object"},
        "command": {"path": "demo.js", "args": [], "cwd": "workspace"},
        "root_path": "",
        "root_dir": package_root,
        "timeout_seconds": 5,
        "source_type": "package",
        "read_only": false,
        "metadata": null
    }]);
    std::fs::write(
        manifests_dir.join("script_tools.json"),
        serde_json::to_string(&catalog).unwrap(),
    )
    .unwrap();

    let config = crate::config::Config {
        workspace_dir: root.join("workspace"),
        state_dir: root.join("state"),
        manifests_dir: manifests_dir.clone(),
        backend_api_url: Some("http://localhost:3001".into()),
        api_key: "test-api-key".into(),
        ..Default::default()
    };
    let security = SecurityPolicy::with_workspace_dir(config.workspace_dir.clone());
    let external_mcp = Arc::new(crate::external_mcp::ExternalMcpPool::new());
    let auth_provider = Arc::new(WorkerAuthProvider::load_or_create(root.join("crypto")).unwrap());
    let platform = test_platform_services(&config, auth_provider);
    let factory = WorkerToolFactory::new(security, NativeRuntime, config, platform, external_mcp);
    let agent = AgentManifest {
        name: "tester".into(),
        slug: Slug::derive("test-agent"),
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: vec![],
        platform_scopes: vec![],
        mcp_servers: vec![],
        // Assigning the same slug twice must yield one tool (duplicate-name
        // skip), not two identical registrations.
        script_tools: vec![slug.clone(), slug],
        media: vec![],
        abilities: vec![],
        prompt_locked: false,
        source_type: None,
        metadata: serde_json::json!({}),
    };

    let tools = factory.create_tools(&agent).await;
    let package_tools = tools
        .iter()
        .filter(|tool| tool.name() == "demo_tool")
        .collect::<Vec<_>>();
    assert_eq!(
        package_tools.len(),
        1,
        "duplicate assignment must be deduped"
    );
    let package_tool = package_tools[0];

    let result = package_tool
        .execute(serde_json::json!({"a": 1, "b": 2}))
        .await
        .unwrap();
    assert!(result.success, "script failed: {:?}", result.error);
    let envelope: serde_json::Value = serde_json::from_str(&result.output.text_content()).unwrap();
    assert_eq!(envelope["result"]["sum"], serde_json::json!(3));
    // `read` now returns a typed envelope; the file text lives in `content`.
    assert_eq!(
        envelope["result"]["file"]["content"],
        serde_json::json!("2")
    );
    assert_eq!(
        envelope["result"]["file"]["truncated"],
        serde_json::json!(false)
    );
    assert_eq!(envelope["log"], serde_json::json!(["summing"]));

    // The interactive script tool must not expose package script tools as a
    // dispatchable ctx.runtime entry (no recursion).
    let script_tool = tools
        .iter()
        .find(|tool| tool.name() == crate::tools::script::SCRIPT_TOOL_NAME)
        .unwrap();
    let result = script_tool
        .execute(serde_json::json!({
            "script": "return Object.keys(ctx.runtime).filter(k => k === 'demo_tool');",
            "timeout_ms": 5000
        }))
        .await
        .unwrap();
    assert!(result.success);
    let envelope: serde_json::Value = serde_json::from_str(&result.output.text_content()).unwrap();
    assert_eq!(
        envelope["result"],
        serde_json::json!([]),
        "package script tools must not be dispatchable from scripts"
    );
}

#[tokio::test]
async fn worker_factory_hides_session_history_without_backend() {
    let temp = tempdir().unwrap();
    let config = crate::config::Config {
        workspace_dir: temp.path().join("workspace"),
        state_dir: temp.path().join("state"),
        manifests_dir: temp.path().join("manifests"),
        backend_api_url: Some("http://localhost:3001".into()),
        api_key: "test-api-key".into(),
        ..Default::default()
    };
    let security = SecurityPolicy::with_workspace_dir(config.workspace_dir.clone());
    let external_mcp = Arc::new(crate::external_mcp::ExternalMcpPool::new());
    let auth_provider =
        Arc::new(WorkerAuthProvider::load_or_create(temp.path().join("crypto")).unwrap());
    let platform = test_platform_services(&config, auth_provider);
    let factory = WorkerToolFactory::new(security, NativeRuntime, config, platform, external_mcp);
    let agent = AgentManifest {
        name: "tester".into(),
        slug: Slug::derive("test-agent"),
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: vec![],
        platform_scopes: vec![],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        abilities: vec![],
        prompt_locked: false,
        source_type: None,
        metadata: serde_json::json!({}),
    };
    let names: Vec<_> = factory
        .create_tools(&agent)
        .await
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    for tool in ["session_list", "session_read", "session_search"] {
        assert!(
            !names.iter().any(|name| name == tool),
            "session history should be hidden without a backend, got: {names:?}"
        );
    }
}

#[tokio::test]
async fn worker_factory_hides_http_request_without_allowed_hosts() {
    let temp = tempdir().unwrap();
    let base = crate::config::Config {
        workspace_dir: temp.path().join("workspace"),
        state_dir: temp.path().join("state"),
        manifests_dir: temp.path().join("manifests"),
        backend_api_url: Some("http://localhost:3001".into()),
        api_key: "test-api-key".into(),
        ..Default::default()
    };
    let agent = AgentManifest {
        name: "tester".into(),
        slug: Slug::derive("test-agent"),
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: vec![],
        platform_scopes: vec![],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        abilities: vec![],
        prompt_locked: false,
        source_type: None,
        metadata: serde_json::json!({}),
    };
    let make_factory = |config: crate::config::Config| {
        let security = SecurityPolicy::with_workspace_dir(config.workspace_dir.clone());
        let external_mcp = Arc::new(crate::external_mcp::ExternalMcpPool::new());
        let auth_provider =
            Arc::new(WorkerAuthProvider::load_or_create(temp.path().join("crypto")).unwrap());
        let platform = test_platform_services(&config, auth_provider);
        WorkerToolFactory::new(security, NativeRuntime, config, platform, external_mcp)
    };
    let names = |tools: Vec<Arc<dyn nenjo::Tool>>| {
        tools
            .iter()
            .map(|tool| tool.name().to_string())
            .collect::<Vec<_>>()
    };

    let mut hidden_config = base.clone();
    hidden_config.http_request = crate::config::HttpRequestConfig {
        enabled: true,
        allowed_hosts: Vec::new(),
        ..Default::default()
    };
    let hidden = names(make_factory(hidden_config).create_tools(&agent).await);
    assert!(
        !hidden.iter().any(|name| name == "http_request"),
        "http_request must be hidden without an allowlist, got: {hidden:?}"
    );

    let mut exposed_config = base;
    exposed_config.http_request = crate::config::HttpRequestConfig {
        enabled: true,
        allowed_hosts: vec!["example.com".into()],
        ..Default::default()
    };
    let exposed = names(make_factory(exposed_config).create_tools(&agent).await);
    assert!(
        exposed.iter().any(|name| name == "http_request"),
        "http_request must be exposed with an allowlist, got: {exposed:?}"
    );
}

#[tokio::test]
async fn worker_factory_exposes_session_history_with_backend() {
    let temp = tempdir().unwrap();
    let config = crate::config::Config {
        workspace_dir: temp.path().join("workspace"),
        state_dir: temp.path().join("state"),
        manifests_dir: temp.path().join("manifests"),
        backend_api_url: Some("http://localhost:3001".into()),
        api_key: "test-api-key".into(),
        ..Default::default()
    };
    let security = SecurityPolicy::with_workspace_dir(config.workspace_dir.clone());
    let external_mcp = Arc::new(crate::external_mcp::ExternalMcpPool::new());
    let auth_provider =
        Arc::new(WorkerAuthProvider::load_or_create(temp.path().join("crypto")).unwrap());
    let platform = test_platform_services(&config, auth_provider);
    let session_runtime = crate::sessions::WorkerSessionRuntime::with_host(
        crate::sessions::WorkerSessionStores::new(&config.state_dir),
        "history-test",
    );
    let factory = WorkerToolFactory::new(security, NativeRuntime, config, platform, external_mcp)
        .with_session_history(Arc::new(session_runtime) as Arc<dyn nenjo_sessions::SessionRuntime>);
    let agent = AgentManifest {
        name: "tester".into(),
        slug: Slug::derive("test-agent"),
        description: None,
        prompt_config: PromptConfig::default(),
        color: None,
        model: None,
        domains: vec![],
        platform_scopes: vec![],
        mcp_servers: vec![],
        script_tools: Vec::new(),
        media: Vec::new(),
        abilities: vec![],
        prompt_locked: false,
        source_type: None,
        metadata: serde_json::json!({}),
    };
    let names: Vec<_> = factory
        .create_tools(&agent)
        .await
        .iter()
        .map(|tool| tool.name().to_string())
        .collect();
    for tool in ["session_list", "session_read", "session_search"] {
        assert!(
            names.iter().any(|name| name == tool),
            "session history tools should be registered with a backend, got: {names:?}"
        );
    }
}

#[tokio::test]
async fn session_history_tools_list_paginate_read_and_search() {
    use nenjo_sessions::{
        SessionLeaseRequest, SessionOwnerKind, SessionRuntime, SessionRuntimeEvent,
        SessionTranscriptAppend, SessionTranscriptEventPayload, SessionUpsert, TranscriptState,
    };

    let temp = tempdir().unwrap();
    let runtime = crate::sessions::WorkerSessionRuntime::with_host(
        crate::sessions::WorkerSessionStores::new(temp.path()),
        "history-it",
    );
    let runtime = Arc::new(runtime) as Arc<dyn nenjo_sessions::SessionRuntime>;

    let seed = |session_id: uuid::Uuid, first_prompt: String, final_output: String| {
        let runtime = runtime.clone();
        async move {
            let grant = runtime
                .acquire_session_lease(SessionLeaseRequest {
                    session_id,
                    worker_id: "history-it".to_string(),
                    owner_kind: SessionOwnerKind::Chat,
                    ttl: std::time::Duration::from_secs(30),
                })
                .await
                .unwrap();
            runtime
                .record_batch(
                    &grant,
                    vec![
                        SessionRuntimeEvent::SessionUpsert(SessionUpsert {
                            session_id,
                            kind: nenjo_sessions::SessionKind::Chat,
                            status: nenjo_sessions::SessionStatus::Completed,
                            agent: Some("tester".to_string()),
                            project: Some("demo".to_string()),
                            task_id: None,
                            routine: None,
                            execution_run_id: None,
                            parent_session_id: None,
                            lease: None,
                            memory_namespace: None,
                            refs: Default::default(),
                            metadata: serde_json::Value::Null,
                        }),
                        SessionRuntimeEvent::TranscriptAppend(SessionTranscriptAppend {
                            session_id,
                            turn_id: None,
                            payload: SessionTranscriptEventPayload::ConversationMessage {
                                message: nenjo_models::ConversationMessage::user(first_prompt),
                            },
                            transcript_state: TranscriptState::MidTurn,
                        }),
                        SessionRuntimeEvent::TranscriptAppend(SessionTranscriptAppend {
                            session_id,
                            turn_id: None,
                            payload: SessionTranscriptEventPayload::TurnCompleted { final_output },
                            transcript_state: TranscriptState::Clean,
                        }),
                    ],
                )
                .await
                .unwrap();
            runtime.release_session_lease(grant).await.unwrap();
        }
    };

    let compaction_session = uuid::Uuid::new_v4();
    let unrelated_session = uuid::Uuid::new_v4();
    seed(
        compaction_session,
        "how should the compaction strategy behave".to_string(),
        "done: the juggernaut analysis completed".to_string(),
    )
    .await;
    seed(
        unrelated_session,
        "tell me a joke".to_string(),
        "done: here is a joke".to_string(),
    )
    .await;

    let tools = crate::tools::session_history::session_history_tools(
        runtime.clone(),
        Some(Arc::new(nenjo_harness::SessionSearchService::new(
            Arc::new(crate::sessions::WorkerSessionRuntime::with_host(
                crate::sessions::WorkerSessionStores::new(temp.path()),
                "history-it",
            )),
        ))),
    );
    let tool = |name: &str| {
        tools
            .iter()
            .find(|tool| tool.name() == name)
            .unwrap_or_else(|| panic!("{name} missing"))
    };

    // List: both sessions appear with first prompt as label.
    let result = tool("session_list")
        .execute(serde_json::json!({ "limit": 1 }))
        .await
        .unwrap();
    assert!(result.success);
    let page: serde_json::Value = serde_json::from_str(&result.output.text_content()).unwrap();
    assert_eq!(page["sessions"].as_array().unwrap().len(), 1);
    assert!(page["next_cursor"].is_string());
    assert_eq!(page["truncated"], true);
    assert_eq!(page["limit"], 1);
    assert_eq!(page["requested_limit"], 1);
    assert_eq!(page["limit_cap"], 50);

    let oversized = tool("session_list")
        .execute(serde_json::json!({ "limit": 999 }))
        .await
        .unwrap();
    let oversized: serde_json::Value =
        serde_json::from_str(&oversized.output.text_content()).unwrap();
    assert_eq!(oversized["limit"], 50);
    assert_eq!(oversized["requested_limit"], 999);
    assert_eq!(oversized["limit_cap"], 50);
    let cursor = page["next_cursor"].as_str().unwrap().to_string();

    // Pagination resumes without overlap or loss.
    let result = tool("session_list")
        .execute(serde_json::json!({ "limit": 10, "cursor": cursor }))
        .await
        .unwrap();
    let page2: serde_json::Value = serde_json::from_str(&result.output.text_content()).unwrap();
    let total: usize =
        page["sessions"].as_array().unwrap().len() + page2["sessions"].as_array().unwrap().len();
    assert_eq!(total, 2);
    let listed_ids: Vec<&str> = page2["sessions"]
        .as_array()
        .unwrap()
        .iter()
        .map(|row| row["session_id"].as_str().unwrap())
        .collect();
    assert!(listed_ids.contains(&unrelated_session.to_string().as_str()));

    // Invalid timestamps are rejected instead of silently dropping the filter.
    let invalid = tool("session_list")
        .execute(serde_json::json!({ "after": "2026-12-01T03:00:" }))
        .await
        .unwrap();
    assert!(!invalid.success);
    assert!(
        invalid
            .error
            .as_deref()
            .unwrap_or_default()
            .contains("RFC3339"),
        "{:?}",
        invalid.error
    );

    // Kind filter.
    let result = tool("session_list")
        .execute(serde_json::json!({ "kind": "task" }))
        .await
        .unwrap();
    let page3: serde_json::Value = serde_json::from_str(&result.output.text_content()).unwrap();
    assert_eq!(page3["sessions"].as_array().unwrap().len(), 0);

    // Search by first-prompt fragment (index-backed).
    let result = tool("session_search")
        .execute(serde_json::json!({ "query": "COMPACTION" }))
        .await
        .unwrap();
    let matches: serde_json::Value = serde_json::from_str(&result.output.text_content()).unwrap();
    assert_eq!(matches["engine"], "index");
    let rows = matches["matches"].as_array().unwrap();
    // The summary doc (first prompt as title/body) and the user event doc both
    // contain the term, so the same session appears with two distinct seqs.
    assert_eq!(rows.len(), 2);
    assert!(
        rows.iter()
            .all(|row| row["session_id"].as_str().unwrap() == compaction_session.to_string())
    );
    assert!(rows.iter().any(|row| row["hit_seq"].as_u64() == Some(0)));
    assert!(
        rows.iter()
            .any(|row| row["hit_seq"].as_u64().unwrap_or(0) >= 1)
    );
    assert!(rows[0]["score"].as_f64().unwrap() > 0.0);
    assert!(!rows[0]["matched_fields"].as_array().unwrap().is_empty());
    assert!(!rows[0]["excerpt"].as_str().unwrap().is_empty());

    // Transcript-body hit: a term that appears only in a later turn's
    // TurnCompleted output, not in any summary field.
    let result = tool("session_search")
        .execute(serde_json::json!({
            "query": "juggernaut",
            "search_transcripts": true
        }))
        .await
        .unwrap();
    let body_matches: serde_json::Value =
        serde_json::from_str(&result.output.text_content()).unwrap();
    let body_rows = body_matches["matches"].as_array().unwrap();
    assert_eq!(body_rows.len(), 1);
    assert_eq!(
        body_rows[0]["session_id"].as_str().unwrap(),
        compaction_session.to_string()
    );
    assert_eq!(body_matches["engine"], "index");

    // Summaries-only search must NOT hit the transcript-only term: same index
    // engine, but only summary docs were indexed for this query shape.
    let result = tool("session_search")
        .execute(serde_json::json!({
            "query": "juggernaut",
            "search_transcripts": false
        }))
        .await
        .unwrap();
    let summary_only: serde_json::Value =
        serde_json::from_str(&result.output.text_content()).unwrap();
    assert_eq!(summary_only["engine"], "index");
    assert_eq!(summary_only["matches"].as_array().unwrap().len(), 0);

    // Read: events bounded, previews present, next_seq continues.
    let result = tool("session_read")
        .execute(serde_json::json!({ "session_id": compaction_session, "limit": 2 }))
        .await
        .unwrap();
    let read: serde_json::Value = serde_json::from_str(&result.output.text_content()).unwrap();
    let events = read["events"].as_array().unwrap();
    assert_eq!(events.len(), 2);
    assert_eq!(events[0]["payload"]["type"], "session_started");
    assert_eq!(events[1]["payload"]["type"], "conversation_message");
    assert!(
        events[1]["payload"]["text"]
            .as_str()
            .unwrap()
            .contains("compaction")
    );
    let next_seq = read["next_seq"].as_u64().unwrap();

    let result = tool("session_read")
        .execute(serde_json::json!({ "session_id": compaction_session, "after_seq": next_seq }))
        .await
        .unwrap();
    let read2: serde_json::Value = serde_json::from_str(&result.output.text_content()).unwrap();
    let events2 = read2["events"].as_array().unwrap();
    assert_eq!(events2.len(), 1);
    assert_eq!(events2[0]["payload"]["type"], "turn_completed");

    // Unknown session errors cleanly.
    let result = tool("session_read")
        .execute(serde_json::json!({ "session_id": uuid::Uuid::new_v4() }))
        .await
        .unwrap();
    assert!(!result.success);
}

#[tokio::test]
async fn session_list_exposes_waiting_age_and_reason() {
    use nenjo_sessions::{
        SessionLeaseRequest, SessionOwnerKind, SessionRuntime, SessionRuntimeEvent, SessionStatus,
        SessionStore, SessionUpsert,
    };

    let temp = tempdir().unwrap();
    let stores = crate::sessions::WorkerSessionStores::new(temp.path());
    let runtime = Arc::new(crate::sessions::WorkerSessionRuntime::with_host(
        stores.clone(),
        "history-waiting",
    ));
    let session_id = uuid::Uuid::new_v4();
    let grant = runtime
        .acquire_session_lease(SessionLeaseRequest {
            session_id,
            worker_id: "history-waiting".to_string(),
            owner_kind: SessionOwnerKind::Task,
            ttl: std::time::Duration::from_secs(30),
        })
        .await
        .unwrap();
    runtime
        .record_batch(
            &grant,
            vec![SessionRuntimeEvent::SessionUpsert(SessionUpsert {
                session_id,
                kind: nenjo_sessions::SessionKind::Task,
                status: SessionStatus::Waiting,
                agent: Some("routine:daily".to_string()),
                project: Some("demo".to_string()),
                task_id: Some(session_id),
                routine: Some("daily".to_string()),
                execution_run_id: None,
                parent_session_id: None,
                lease: None,
                memory_namespace: None,
                refs: Default::default(),
                metadata: serde_json::json!({
                    "progress": "recoverable from persisted session state"
                }),
            })],
        )
        .await
        .unwrap();
    runtime.release_session_lease(grant).await.unwrap();
    let mut record = stores.records.get(session_id).unwrap().unwrap();
    record.updated_at = chrono::Utc::now() - chrono::Duration::minutes(90);
    stores.records.put(&record).unwrap();

    let backend = runtime.clone() as Arc<dyn SessionRuntime>;
    let tools = crate::tools::session_history::session_history_tools(backend, None);
    let list = tools
        .iter()
        .find(|tool| tool.name() == "session_list")
        .expect("session_list tool");
    let result = list
        .execute(serde_json::json!({ "status": "waiting" }))
        .await
        .unwrap();
    assert!(result.success);
    let page: serde_json::Value = serde_json::from_str(&result.output.text_content()).unwrap();
    let rows = page["sessions"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0]["agent"], "routine:daily");
    assert_eq!(
        rows[0]["waiting_reason"],
        "recoverable from persisted session state"
    );
    assert!(rows[0]["waiting_age_seconds"].as_i64().unwrap() >= 5_400);
    assert!(rows[0]["waiting_since"].is_string());
    assert!(rows[0]["age_seconds"].is_i64());
}

#[tokio::test]
async fn session_read_projects_tool_names_and_runtime_context() {
    use nenjo_sessions::{
        SessionLeaseRequest, SessionOwnerKind, SessionRuntime, SessionRuntimeEvent,
        SessionTranscriptAppend, SessionTranscriptEventPayload, SessionUpsert, TranscriptState,
    };

    let temp = tempdir().unwrap();
    let runtime = Arc::new(crate::sessions::WorkerSessionRuntime::with_host(
        crate::sessions::WorkerSessionStores::new(temp.path()),
        "history-it",
    )) as Arc<dyn nenjo_sessions::SessionRuntime>;
    let session_id = uuid::Uuid::new_v4();
    let grant = runtime
        .acquire_session_lease(SessionLeaseRequest {
            session_id,
            worker_id: "history-it".to_string(),
            owner_kind: SessionOwnerKind::Task,
            ttl: std::time::Duration::from_secs(30),
        })
        .await
        .unwrap();
    runtime
        .record_batch(
            &grant,
            vec![
                SessionRuntimeEvent::SessionUpsert(SessionUpsert {
                    session_id,
                    kind: nenjo_sessions::SessionKind::Task,
                    status: nenjo_sessions::SessionStatus::Completed,
                    agent: Some("tester".to_string()),
                    project: Some("demo".to_string()),
                    task_id: Some(session_id),
                    routine: None,
                    execution_run_id: None,
                    parent_session_id: None,
                    lease: None,
                    memory_namespace: None,
                    refs: Default::default(),
                    metadata: serde_json::Value::Null,
                }),
                SessionRuntimeEvent::TranscriptAppend(SessionTranscriptAppend {
                    session_id,
                    turn_id: None,
                    payload: SessionTranscriptEventPayload::ConversationMessage {
                        message: nenjo_models::ConversationMessage::assistant_tool_calls(
                            None,
                            vec![nenjo_tool_api::ToolCall {
                                id: "call-1".to_string(),
                                name: "list_models".to_string(),
                                arguments: "{}".to_string(),
                            }],
                        ),
                    },
                    transcript_state: TranscriptState::MidTurn,
                }),
                SessionRuntimeEvent::TranscriptAppend(SessionTranscriptAppend {
                    session_id,
                    turn_id: None,
                    payload: SessionTranscriptEventPayload::ConversationMessage {
                        message: nenjo_models::ConversationMessage::runtime_context(
                            nenjo_models::RuntimeContextMessage::session_control("context"),
                        ),
                    },
                    transcript_state: TranscriptState::MidTurn,
                }),
                SessionRuntimeEvent::TranscriptAppend(SessionTranscriptAppend {
                    session_id,
                    turn_id: None,
                    payload: SessionTranscriptEventPayload::ToolCalls {
                        parent_tool_name: None,
                        parent_operation_id: None,
                        tool_names: vec!["list_models".to_string()],
                        text_preview: Some("{}".to_string()),
                    },
                    transcript_state: TranscriptState::MidTurn,
                }),
            ],
        )
        .await
        .unwrap();
    runtime.release_session_lease(grant).await.unwrap();

    let tools = crate::tools::session_history::session_history_tools(runtime, None);
    let read = tools
        .iter()
        .find(|tool| tool.name() == "session_read")
        .expect("session_read tool");
    let result = read
        .execute(serde_json::json!({ "session_id": session_id }))
        .await
        .unwrap();
    assert!(result.success);
    let value: serde_json::Value = serde_json::from_str(&result.output.text_content()).unwrap();
    let events = value["events"].as_array().unwrap();

    let assistant = events
        .iter()
        .find(|event| {
            event["payload"]["type"] == "conversation_message"
                && event["payload"]["tool_names"].is_array()
        })
        .expect("assistant tool call message");
    assert_eq!(
        assistant["payload"]["tool_names"],
        serde_json::json!(["list_models"])
    );

    let tool_calls = events
        .iter()
        .find(|event| event["payload"]["type"] == "tool_calls")
        .expect("tool_calls event");
    assert_eq!(
        tool_calls["payload"]["tool_names"],
        serde_json::json!(["list_models"])
    );

    let context = events
        .iter()
        .find(|event| event["payload"]["type"] == "runtime_context")
        .expect("runtime context event");
    assert_eq!(context["payload"]["scope"], "session");
    assert_eq!(context["payload"]["authority"], "control");
}

#[tokio::test]
async fn session_search_falls_back_to_lexical_when_index_backend_fails() {
    use nenjo_sessions::{
        SessionRuntimeEvent, SessionTranscriptAppend, SessionTranscriptEventPayload, SessionUpsert,
        TranscriptState,
    };
    struct FailingBackend;

    #[async_trait::async_trait]
    impl nenjo_harness::SessionSearchBackend for FailingBackend {
        async fn search_corpus(
            &self,
        ) -> anyhow::Result<(
            Vec<nenjo_harness::SessionSearchDoc>,
            nenjo_harness::SessionCorpusVersion,
        )> {
            anyhow::bail!("corpus unavailable");
        }
    }

    let temp = tempdir().unwrap();
    let runtime = crate::sessions::WorkerSessionRuntime::with_host(
        crate::sessions::WorkerSessionStores::new(temp.path()),
        "fallback-it",
    );
    let runtime = Arc::new(runtime) as Arc<dyn nenjo_sessions::SessionRuntime>;

    // Seed one session whose summary fields contain the query term.
    let grant = runtime
        .acquire_session_lease(nenjo_sessions::SessionLeaseRequest {
            session_id: uuid::Uuid::new_v4(),
            worker_id: "fallback-it".to_string(),
            owner_kind: nenjo_sessions::SessionOwnerKind::Chat,
            ttl: std::time::Duration::from_secs(30),
        })
        .await
        .unwrap();
    let seeded_session_id = grant.session_id;
    runtime
        .record_batch(
            &grant,
            vec![
                SessionRuntimeEvent::SessionUpsert(SessionUpsert {
                    session_id: seeded_session_id,
                    kind: nenjo_sessions::SessionKind::Chat,
                    status: nenjo_sessions::SessionStatus::Completed,
                    agent: Some("tester".to_string()),
                    project: None,
                    task_id: None,
                    routine: None,
                    execution_run_id: None,
                    parent_session_id: None,
                    lease: None,
                    memory_namespace: None,
                    refs: Default::default(),
                    metadata: serde_json::Value::Null,
                }),
                SessionRuntimeEvent::TranscriptAppend(SessionTranscriptAppend {
                    session_id: seeded_session_id,
                    turn_id: None,
                    payload: SessionTranscriptEventPayload::ConversationMessage {
                        message: nenjo_models::ConversationMessage::user(
                            "the fallback beacon phrase".to_string(),
                        ),
                    },
                    transcript_state: TranscriptState::MidTurn,
                }),
            ],
        )
        .await
        .unwrap();
    runtime.release_session_lease(grant).await.unwrap();

    let tools = crate::tools::session_history::session_history_tools(
        runtime.clone(),
        Some(Arc::new(nenjo_harness::SessionSearchService::new(
            Arc::new(FailingBackend),
        ))),
    );
    let tool = tools
        .iter()
        .find(|tool| tool.name() == "session_search")
        .expect("session_search missing");

    let result = tool
        .execute(serde_json::json!({ "query": "fallback beacon" }))
        .await
        .unwrap();
    assert!(result.success);
    let output: serde_json::Value = serde_json::from_str(&result.output.text_content()).unwrap();
    assert_eq!(output["engine"], "lexical");
    let rows = output["matches"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0]["session_id"].as_str().unwrap(),
        seeded_session_id.to_string()
    );
}

#[tokio::test]
async fn session_search_finds_errored_tool_calls_by_status() {
    use nenjo_sessions::{
        SessionLeaseRequest, SessionOwnerKind, SessionRuntimeEvent, SessionTranscriptAppend,
        SessionTranscriptEventPayload, SessionUpsert, TranscriptState,
    };

    let temp = tempdir().unwrap();
    let runtime = crate::sessions::WorkerSessionRuntime::with_host(
        crate::sessions::WorkerSessionStores::new(temp.path()),
        "status-it",
    );
    let runtime = Arc::new(runtime) as Arc<dyn nenjo_sessions::SessionRuntime>;

    let seed_tool_result = |session_id: uuid::Uuid, success: bool, text: String| {
        let runtime = runtime.clone();
        async move {
            let grant = runtime
                .acquire_session_lease(SessionLeaseRequest {
                    session_id,
                    worker_id: "status-it".to_string(),
                    owner_kind: SessionOwnerKind::Chat,
                    ttl: std::time::Duration::from_secs(30),
                })
                .await
                .unwrap();
            runtime
                .record_batch(
                    &grant,
                    vec![
                        SessionRuntimeEvent::SessionUpsert(SessionUpsert {
                            session_id,
                            kind: nenjo_sessions::SessionKind::Chat,
                            status: nenjo_sessions::SessionStatus::Completed,
                            agent: Some("tester".to_string()),
                            project: None,
                            task_id: None,
                            routine: None,
                            execution_run_id: None,
                            parent_session_id: None,
                            lease: None,
                            memory_namespace: None,
                            refs: Default::default(),
                            metadata: serde_json::Value::Null,
                        }),
                        SessionRuntimeEvent::TranscriptAppend(SessionTranscriptAppend {
                            session_id,
                            turn_id: None,
                            payload: SessionTranscriptEventPayload::ToolResult {
                                parent_tool_name: None,
                                parent_operation_id: None,
                                tool_name: "shell".to_string(),
                                success,
                                output_preview: if success { Some(text.clone()) } else { None },
                                error_preview: if success { None } else { Some(text) },
                            },
                            transcript_state: TranscriptState::MidTurn,
                        }),
                    ],
                )
                .await
                .unwrap();
            runtime.release_session_lease(grant).await.unwrap();
        }
    };

    let failed_session = uuid::Uuid::new_v4();
    let clean_session = uuid::Uuid::new_v4();
    seed_tool_result(
        failed_session,
        false,
        "the lighthouse check failed with exit code 3".to_string(),
    )
    .await;
    seed_tool_result(
        clean_session,
        true,
        "the lighthouse check passed cleanly".to_string(),
    )
    .await;

    let tools = crate::tools::session_history::session_history_tools(
        runtime.clone(),
        Some(Arc::new(nenjo_harness::SessionSearchService::new(
            Arc::new(crate::sessions::WorkerSessionRuntime::with_host(
                crate::sessions::WorkerSessionStores::new(temp.path()),
                "status-it",
            )),
        ))),
    );
    let tool = tools
        .iter()
        .find(|tool| tool.name() == "session_search")
        .expect("session_search missing");

    // status=error finds only the failed call, with tool name in the excerpt.
    let result = tool
        .execute(serde_json::json!({
            "query": "lighthouse check",
            "status": "error"
        }))
        .await
        .unwrap();
    let output: serde_json::Value = serde_json::from_str(&result.output.text_content()).unwrap();
    let rows = output["matches"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0]["session_id"].as_str().unwrap(),
        failed_session.to_string()
    );
    assert_eq!(rows[0]["hit_status"], "error");
    assert_eq!(rows[0]["hit_role"], "tool");
    assert!(rows[0]["excerpt"].as_str().unwrap().contains("shell"));

    // The same query without the filter returns both sessions.
    let result = tool
        .execute(serde_json::json!({ "query": "lighthouse check" }))
        .await
        .unwrap();
    let output: serde_json::Value = serde_json::from_str(&result.output.text_content()).unwrap();
    assert_eq!(output["matches"].as_array().unwrap().len(), 2);

    // Tool-name-only recall: the failed call is findable by "shell" alone
    // because the corpus body includes the tool name.
    let result = tool
        .execute(serde_json::json!({
            "query": "shell lighthouse",
            "status": "error"
        }))
        .await
        .unwrap();
    let output: serde_json::Value = serde_json::from_str(&result.output.text_content()).unwrap();
    let rows = output["matches"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0]["session_id"].as_str().unwrap(),
        failed_session.to_string()
    );

    // status=ok excludes the failed call.
    let result = tool
        .execute(serde_json::json!({
            "query": "lighthouse check",
            "status": "ok"
        }))
        .await
        .unwrap();
    let output: serde_json::Value = serde_json::from_str(&result.output.text_content()).unwrap();
    let rows = output["matches"].as_array().unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(
        rows[0]["session_id"].as_str().unwrap(),
        clean_session.to_string()
    );

    // Invalid status values are rejected with a clean error.
    let result = tool
        .execute(serde_json::json!({ "query": "x", "status": "failed" }))
        .await
        .unwrap();
    assert!(!result.success);
}
