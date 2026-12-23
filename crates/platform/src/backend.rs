//! Platform-backed manifest backend implementations.

use std::collections::HashMap;
use std::path::{Path, PathBuf};
use std::sync::Arc;

use anyhow::{Context, Result, anyhow, bail};
use async_trait::async_trait;
use nenjo::manifest::{
    AbilityManifest, AgentManifest, CommandManifest, ContextBlockManifest, CouncilManifest,
    DomainManifest, Manifest, ManifestIdentity, ManifestResource, ManifestResourceKind,
    ModelManifest, ProjectManifest, RoutineManifest,
};
use nenjo::{ManifestReader, ManifestWriter, Slug};
use uuid::Uuid;

use crate::client::{
    CouncilCreateApiBody, CouncilCreateMemberApiBody, KnowledgeDocEdgeReplaceItem,
    KnowledgeDocEdgeResponse, PlatformManifestClient,
};
use crate::library_knowledge::{
    LibraryKnowledgePackCacheEntry, ReplaceDocumentEdges, ensure_library_knowledge_pack_cache,
    library_knowledge_doc_relative_path, remove_library_knowledge_entry,
    upsert_library_knowledge_entry_with_edges, write_library_document_content,
};
use crate::manifest_contract::{
    AbilityPromptRecord, AgentRecord, ContextBlockContentRecord, DomainPromptRecord,
    KnowledgeDocumentEdgeRecord, KnowledgeDocumentRecord, RoutineRecord,
};
use crate::manifest_kinds::{ContentScope, SensitiveContentKind};
use crate::manifest_mcp::*;
use crate::prompt_merge::merge_prompt_config;
use crate::resource_ids::{PlatformResourceIdStore, PlatformResourceKind};

fn knowledge_edge_record_from_response(
    edge: KnowledgeDocEdgeResponse,
) -> KnowledgeDocumentEdgeRecord {
    edge
}

fn levenshtein_distance(left: &str, right: &str) -> usize {
    let left = left.chars().collect::<Vec<_>>();
    let right = right.chars().collect::<Vec<_>>();
    if left.is_empty() {
        return right.len();
    }
    if right.is_empty() {
        return left.len();
    }
    let mut previous = (0..=right.len()).collect::<Vec<_>>();
    let mut current = vec![0; right.len() + 1];
    for (left_index, left_char) in left.iter().enumerate() {
        current[0] = left_index + 1;
        for (right_index, right_char) in right.iter().enumerate() {
            let substitution = previous[right_index] + usize::from(left_char != right_char);
            current[right_index + 1] = substitution
                .min(previous[right_index + 1] + 1)
                .min(current[right_index] + 1);
        }
        std::mem::swap(&mut previous, &mut current);
    }
    previous[right.len()]
}

fn nearest_slug<'a>(query: &str, candidates: &[&'a str]) -> Option<&'a str> {
    let query_lower = query.to_ascii_lowercase();
    let mut best: Option<(usize, usize, usize, &'a str)> = None;
    for candidate in candidates.iter().copied() {
        let candidate_lower = candidate.to_ascii_lowercase();
        let distance = levenshtein_distance(&query_lower, &candidate_lower);
        let max_len = query_lower
            .chars()
            .count()
            .max(candidate_lower.chars().count())
            .max(1);
        let suffix_match =
            candidate_lower.ends_with(&query_lower) || query_lower.ends_with(&candidate_lower);
        // Require at least 0.4 normalized similarity unless one slug is a
        // suffix of the other (e.g. a guessed shorter/longer routine name).
        if !suffix_match && distance * 5 > max_len * 2 {
            continue;
        }
        let candidate_key = (
            distance,
            usize::from(!suffix_match),
            candidate.len(),
            candidate,
        );
        if best.is_none_or(|best_key| candidate_key < best_key) {
            best = Some(candidate_key);
        }
    }
    best.map(|(_, _, _, candidate)| candidate)
}

/// Build the not-found error for a routine lookup, including a nearest match
/// and the bounded list of available routine slugs.
pub(crate) fn routine_not_found_error(query: &Slug, candidates: &[Slug]) -> anyhow::Error {
    let mut available = candidates.iter().map(Slug::as_str).collect::<Vec<_>>();
    available.sort_unstable();
    available.dedup();

    let mut message = format!("routine not found in local manifest: {query}");
    if let Some(nearest) = nearest_slug(query.as_str(), &available) {
        message.push_str(&format!("; did you mean '{nearest}'?"));
    }
    if available.is_empty() {
        message.push_str("; no routines are available in the manifest");
    } else {
        const MAX_AVAILABLE: usize = 20;
        message.push_str("; available routines: ");
        message.push_str(
            &available
                .iter()
                .take(MAX_AVAILABLE)
                .copied()
                .collect::<Vec<_>>()
                .join(", "),
        );
        if available.len() > MAX_AVAILABLE {
            message.push_str(&format!(
                ", ... ({} total; call list_routines to enumerate)",
                available.len()
            ));
        }
    }
    anyhow::anyhow!(message)
}

fn local_agent_from_record(agent: AgentRecord) -> AgentManifest {
    agent.to_manifest(agent.resolved_prompt_config())
}

fn local_domain_from_document(domain: DomainDocument) -> DomainManifest {
    DomainManifest {
        slug: domain.summary.slug,
        name: domain.summary.name,
        path: domain.summary.path,
        description: domain.summary.description,
        command: domain.command,
        platform_scopes: domain.platform_scopes,
        abilities: domain.abilities,
        mcp_servers: domain.mcp_servers,
        script_tools: domain.script_tools,
        media: Vec::new(),
        prompt_config: domain.prompt_config,
    }
}

fn local_council_from_document(council: &CouncilDocument) -> CouncilManifest {
    CouncilManifest {
        slug: council.summary.slug.clone(),
        name: council.summary.name.clone(),
        leader_agent: council.summary.leader_agent.clone(),
        members: council
            .members
            .iter()
            .map(|member| nenjo::manifest::CouncilMemberManifest {
                agent: member.agent.clone(),
                priority: member.priority,
            })
            .collect(),
        delegation_strategy: council.summary.delegation_strategy,
    }
}

fn local_routine_from_document(routine: &RoutineDocument) -> RoutineManifest {
    RoutineManifest {
        name: routine.summary.name.clone(),
        slug: routine.summary.slug.clone(),
        description: routine.summary.description.clone(),
        steps: routine
            .steps
            .iter()
            .map(|step| nenjo::manifest::RoutineStepManifest {
                slug: step.slug.clone(),
                routine: step.routine.clone(),
                name: step.name.clone(),
                step_type: step.step_type,
                council: step.council.clone(),
                agent: step.agent.clone(),
                config: step.config.clone(),
                order_index: step.order_index,
            })
            .collect(),
        edges: routine
            .edges
            .iter()
            .map(|edge| nenjo::manifest::RoutineEdgeManifest {
                routine: edge.routine.clone(),
                source_step: edge.source_step.clone(),
                target_step: edge.target_step.clone(),
                condition: edge.condition,
                purpose: edge.purpose.clone(),
                handoff_instructions: edge.handoff_instructions.clone(),
                handoff_schema: edge.handoff_schema.clone(),
                max_retries: edge.max_retries,
            })
            .collect(),
        entry_steps: routine.entry_steps.clone(),
    }
}

fn preserve_existing_routine_step_state(
    graph: &mut RoutineGraphInput,
    existing: Option<&RoutineRecord>,
) {
    let Some(existing) = existing else {
        return;
    };
    let existing_by_slug = existing
        .steps
        .iter()
        .map(|step| (step.slug.as_str(), step))
        .collect::<HashMap<_, _>>();

    for step in &mut graph.steps {
        let Some(stored) = existing_by_slug.get(step.slug.as_str()) else {
            continue;
        };
        if step.id.is_none() {
            step.id = Some(stored.id);
        }
        if matches!(
            step.step_type,
            nenjo::manifest::RoutineStepType::Agent | nenjo::manifest::RoutineStepType::Gate
        ) && step.encrypted_payload.is_none()
        {
            step.encrypted_payload = stored.encrypted_payload.clone();
        }
        if step.position_x.is_none() {
            step.position_x = Some(stored.position_x);
        }
        if step.position_y.is_none() {
            step.position_y = Some(stored.position_y);
        }
    }
}

fn decoded_routine_step_instructions(payload: serde_json::Value) -> Option<String> {
    payload
        .get("instructions")
        .and_then(serde_json::Value::as_str)
        .map(str::to_string)
        .or_else(|| payload.as_str().map(str::to_string))
}

fn merge_retained_routine_step_instructions(
    document: &mut RoutineDocument,
    retained: Option<&RoutineManifest>,
) {
    let Some(retained) = retained else {
        return;
    };
    let retained = retained
        .steps
        .iter()
        .filter_map(|step| {
            step.config
                .get("instructions")
                .and_then(serde_json::Value::as_str)
                .map(|instructions| (&step.slug, instructions))
        })
        .collect::<HashMap<_, _>>();

    for step in &mut document.steps {
        if step
            .config
            .get("instructions")
            .and_then(serde_json::Value::as_str)
            .is_some()
        {
            continue;
        }
        let Some(instructions) = retained.get(&step.slug) else {
            continue;
        };
        if let Some(config) = step.config.as_object_mut() {
            config.insert(
                "instructions".to_string(),
                serde_json::Value::String((*instructions).to_string()),
            );
        }
    }
}

fn command_matches_ref(command: &CommandManifest, command_ref: &str) -> bool {
    command.manifest_slug().as_str() == command_ref
        || command.command == command_ref
        || command.command.trim_start_matches('/') == command_ref
}

fn ability_matches_ref(ability: &AbilityManifest, ability_ref: &Slug) -> bool {
    ability.manifest_slug() == ability_ref
}

fn agent_matches_ref(agent: &AgentManifest, agent_ref: &Slug) -> bool {
    agent.manifest_slug() == agent_ref
}

fn domain_matches_ref(domain: &DomainManifest, domain_ref: &Slug) -> bool {
    domain.slug() == *domain_ref
}

fn routine_matches_ref(routine: &RoutineManifest, routine_ref: &Slug) -> bool {
    routine.manifest_slug() == routine_ref
}

fn model_matches_ref(model: &ModelManifest, model_ref: &Slug) -> bool {
    model.manifest_slug() == model_ref
}

fn council_matches_ref(council: &CouncilManifest, council_ref: &Slug) -> bool {
    council.manifest_slug() == council_ref
}

fn context_block_matches_ref(
    context_block: &ContextBlockManifest,
    context_block_ref: &Slug,
) -> bool {
    context_block.slug() == *context_block_ref
}

fn project_matches_ref(project: &ProjectManifest, project_ref: &Slug) -> bool {
    project.manifest_slug() == project_ref
}

#[async_trait]
/// Encodes and decodes sensitive manifest payloads that should not be sent in plaintext.
pub trait SensitivePayloadEncoder: Send + Sync {
    /// Encode a payload before it is sent to the platform.
    async fn encode_payload(
        &self,
        account_id: Uuid,
        object_id: Uuid,
        object_type: &str,
        payload: &serde_json::Value,
    ) -> Result<Option<serde_json::Value>>;

    /// Encode a payload with an explicit account-content scope.
    async fn encode_payload_with_scope(
        &self,
        scope: ContentScope,
        account_id: Uuid,
        object_id: Uuid,
        object_type: &str,
        payload: &serde_json::Value,
    ) -> Result<Option<serde_json::Value>> {
        let _ = scope;
        self.encode_payload(account_id, object_id, object_type, payload)
            .await
    }

    /// Decode a payload returned from the platform.
    ///
    /// Returning `Ok(None)` indicates that the caller cannot decode the payload yet.
    async fn decode_payload(
        &self,
        _payload: &serde_json::Value,
    ) -> Result<Option<serde_json::Value>> {
        Ok(None)
    }
}

#[derive(Debug, Clone, Default)]
/// Encoder implementation that leaves sensitive payload handling to the platform.
pub struct NoopSensitivePayloadEncoder;

#[async_trait]
impl SensitivePayloadEncoder for NoopSensitivePayloadEncoder {
    async fn encode_payload(
        &self,
        _account_id: Uuid,
        _object_id: Uuid,
        _object_type: &str,
        _payload: &serde_json::Value,
    ) -> Result<Option<serde_json::Value>> {
        Ok(None)
    }
}

#[derive(Clone)]
/// Manifest MCP backend that serves local state and persists mutations back to the platform API.
pub struct PlatformManifestBackend<L, E> {
    local_store: Arc<L>,
    platform_client: PlatformManifestClient,
    sensitive_payload_encoder: E,
    workspace_dir: Option<PathBuf>,
    library_dir: Option<PathBuf>,
    cached_org_id: Option<Uuid>,
    current_library_slug: Option<String>,
    resource_ids: Option<Arc<PlatformResourceIdStore>>,
    read_only_manifest: Option<Arc<Manifest>>,
}

impl<L, E> PlatformManifestBackend<L, E> {
    /// Create a backend backed by a local manifest store and platform HTTP client.
    pub fn new(
        local_store: Arc<L>,
        platform_client: PlatformManifestClient,
        sensitive_payload_encoder: E,
    ) -> Self {
        Self {
            local_store,
            platform_client,
            sensitive_payload_encoder,
            workspace_dir: None,
            library_dir: None,
            cached_org_id: None,
            current_library_slug: None,
            resource_ids: None,
            read_only_manifest: None,
        }
    }

    /// Attach the worker workspace root used for local-first library knowledge reads.
    pub fn with_workspace_dir(mut self, workspace_dir: PathBuf) -> Self {
        self.workspace_dir = Some(workspace_dir);
        self
    }

    /// Attach the local library cache root used for local-first knowledge reads.
    pub fn with_library_dir(mut self, library_dir: PathBuf) -> Self {
        self.library_dir = Some(library_dir);
        self
    }

    /// Attach the org id cached from worker bootstrap metadata.
    pub fn with_cached_org_id(mut self, org_id: Option<Uuid>) -> Self {
        self.cached_org_id = org_id.filter(|id| !id.is_nil());
        self
    }

    /// Attach the default library slug used to resolve the `workspace` library pack alias.
    pub fn with_current_library_slug(mut self, pack_slug: Option<String>) -> Self {
        self.current_library_slug = pack_slug.filter(|slug| !slug.trim().is_empty());
        self
    }

    /// Attach the platform-private resource id sidecar used for encrypted write metadata.
    pub fn with_resource_id_store(mut self, resource_ids: Arc<PlatformResourceIdStore>) -> Self {
        self.resource_ids = Some(resource_ids);
        self
    }

    /// Attach read-only runtime resources, such as package-installed manifests,
    /// that should be queryable but never used as the mutable write source.
    pub fn with_read_only_manifest(mut self, manifest: Arc<Manifest>) -> Self {
        self.read_only_manifest = Some(manifest);
        self
    }

    /// Return the local manifest store used for cached reads and write-through updates.
    pub fn local_store(&self) -> &Arc<L> {
        &self.local_store
    }

    /// Return the platform HTTP client used for remote hydration and persistence.
    pub fn platform_client(&self) -> &PlatformManifestClient {
        &self.platform_client
    }
}

impl<L, E> PlatformManifestBackend<L, E>
where
    L: ManifestReader + ManifestWriter + Send + Sync,
    E: SensitivePayloadEncoder,
{
    async fn merged_manifest(&self) -> Result<Manifest> {
        let mut manifest = self
            .read_only_manifest
            .as_deref()
            .cloned()
            .unwrap_or_default();
        manifest.merge(self.local_store.load_manifest().await?);
        Ok(manifest)
    }

    fn read_only_ability(&self, ability_ref: &Slug) -> Option<AbilityManifest> {
        self.read_only_manifest
            .as_ref()?
            .abilities
            .iter()
            .find(|ability| ability_matches_ref(ability, ability_ref))
            .cloned()
    }

    fn read_only_domain(&self, domain_ref: &Slug) -> Option<DomainManifest> {
        self.read_only_manifest
            .as_ref()?
            .domains
            .iter()
            .find(|domain| domain_matches_ref(domain, domain_ref))
            .cloned()
    }

    async fn decode_manifest_payload(
        &self,
        payload: &nenjo_events::EncryptedPayload,
        content_kind: SensitiveContentKind,
    ) -> Result<Option<serde_json::Value>> {
        let expected_object_type = content_kind.encrypted_object_type();
        if payload.object_type != expected_object_type {
            bail!(
                "manifest record carried encrypted payload type {}; expected {expected_object_type}",
                payload.object_type,
            );
        }

        self.sensitive_payload_encoder
            .decode_payload(&serde_json::to_value(payload)?)
            .await
    }

    async fn decode_domain_prompt_record(
        &self,
        mut record: DomainPromptRecord,
    ) -> Result<DomainPromptRecord> {
        let Some(payload) = record.encrypted_payload.as_ref() else {
            return Ok(record);
        };
        let Some(decoded) = self
            .decode_manifest_payload(payload, SensitiveContentKind::DomainPrompt)
            .await?
        else {
            return Ok(record);
        };

        record.prompt_config = Some(
            serde_json::from_value(decoded)
                .context("failed to decode encrypted domain prompt payload")?,
        );
        record.encrypted_payload = None;
        Ok(record)
    }

    async fn decode_agent_prompt_record(&self, mut record: AgentRecord) -> Result<AgentRecord> {
        let Some(payload) = record.encrypted_payload.as_ref() else {
            return Ok(record);
        };
        let Some(decoded) = self
            .decode_manifest_payload(payload, SensitiveContentKind::AgentPrompt)
            .await?
        else {
            return Ok(record);
        };

        record.prompt_config = Some(
            serde_json::from_value(decoded)
                .context("failed to decode encrypted agent prompt payload")?,
        );
        record.encrypted_payload = None;
        Ok(record)
    }

    async fn decode_ability_prompt_record(
        &self,
        mut record: AbilityPromptRecord,
    ) -> Result<AbilityPromptRecord> {
        let Some(payload) = record.encrypted_payload.as_ref() else {
            return Ok(record);
        };
        let Some(decoded) = self
            .decode_manifest_payload(payload, SensitiveContentKind::AbilityPrompt)
            .await?
        else {
            return Ok(record);
        };

        record.prompt_config = Some(
            serde_json::from_value(decoded)
                .context("failed to decode encrypted ability prompt payload")?,
        );
        record.encrypted_payload = None;
        Ok(record)
    }

    async fn decode_context_block_content_record(
        &self,
        mut record: ContextBlockContentRecord,
    ) -> Result<ContextBlockContentRecord> {
        let Some(payload) = record.encrypted_payload.as_ref() else {
            return Ok(record);
        };
        let Some(decoded) = self
            .decode_manifest_payload(payload, SensitiveContentKind::ContextBlockContent)
            .await?
        else {
            return Ok(record);
        };

        record.template = Some(
            serde_json::from_value(decoded)
                .context("failed to decode encrypted context block template payload")?,
        );
        record.encrypted_payload = None;
        Ok(record)
    }

    async fn decode_routine_step_instruction_records(
        &self,
        mut record: RoutineRecord,
    ) -> Result<RoutineRecord> {
        let expected_object_type =
            SensitiveContentKind::RoutineStepInstructions.encrypted_object_type();
        for step in &mut record.steps {
            let Some(payload) = step.encrypted_payload.as_ref() else {
                continue;
            };
            let object_type = payload
                .get("object_type")
                .and_then(serde_json::Value::as_str)
                .unwrap_or_default();
            if object_type != expected_object_type {
                bail!(
                    "routine step {} carried encrypted payload type {}; expected {expected_object_type}",
                    step.slug,
                    object_type,
                );
            }
            let object_id = payload
                .get("object_id")
                .and_then(serde_json::Value::as_str)
                .ok_or_else(|| {
                    anyhow!(
                        "routine step {} encrypted payload is missing object_id",
                        step.slug
                    )
                })?;
            let object_id = Uuid::parse_str(object_id).with_context(|| {
                format!(
                    "routine step {} encrypted payload has an invalid object_id",
                    step.slug
                )
            })?;
            if object_id != step.id {
                bail!(
                    "routine step {} encrypted payload object id did not match its step id",
                    step.slug,
                );
            }
            let Some(decoded) = self
                .sensitive_payload_encoder
                .decode_payload(payload)
                .await?
            else {
                continue;
            };
            let instructions = decoded_routine_step_instructions(decoded).ok_or_else(|| {
                anyhow!(
                    "failed to decode encrypted instructions for routine step {}",
                    step.slug
                )
            })?;
            let config = step.config.as_object_mut().ok_or_else(|| {
                anyhow!("routine step {} config must be a JSON object", step.slug)
            })?;
            config.insert(
                "instructions".to_string(),
                serde_json::Value::String(instructions),
            );
            step.encrypted_payload = None;
        }
        Ok(record)
    }

    fn platform_object_id(&self, kind: PlatformResourceKind, slug: &Slug) -> Result<Uuid> {
        let store = self.resource_ids.as_ref().ok_or_else(|| {
            anyhow!(
                "missing platform resource id store for {} {}; refresh manifest",
                kind.as_str(),
                slug
            )
        })?;
        store.get(kind, slug)?.ok_or_else(|| {
            anyhow!(
                "missing platform object id for {} {}; refresh manifest",
                kind.as_str(),
                slug
            )
        })
    }

    fn record_platform_object_id(
        &self,
        kind: PlatformResourceKind,
        slug: &Slug,
        id: Uuid,
    ) -> Result<()> {
        if let Some(store) = self.resource_ids.as_ref() {
            store.upsert(kind, slug, id)?;
        }
        Ok(())
    }

    fn move_platform_object_id(
        &self,
        kind: PlatformResourceKind,
        old_slug: &Slug,
        new_slug: &Slug,
    ) -> Result<()> {
        if let Some(store) = self.resource_ids.as_ref()
            && let Some(id) = store.get(kind, old_slug)?
        {
            store.upsert(kind, new_slug, id)?;
            if old_slug != new_slug {
                store.remove(kind, old_slug)?;
            }
        }
        Ok(())
    }

    fn knowledge_document_object_id(&self, pack: &Slug, doc: &Slug) -> Result<Option<Uuid>> {
        let Some(store) = self.resource_ids.as_ref() else {
            return Ok(None);
        };
        store.get_knowledge_document(pack, doc)
    }

    fn record_knowledge_document_id(&self, pack: &Slug, doc: &Slug, id: Uuid) -> Result<()> {
        if let Some(store) = self.resource_ids.as_ref() {
            store.upsert_knowledge_document(pack, doc, id)?;
        }
        Ok(())
    }

    fn remove_knowledge_document_id(&self, pack: &Slug, doc: &Slug) -> Result<()> {
        if let Some(store) = self.resource_ids.as_ref() {
            store.remove_knowledge_document(pack, doc)?;
        }
        Ok(())
    }

    async fn local_manifest_org_id(&self) -> Result<Uuid> {
        if let Some(org_id) = self.cached_org_id {
            return Ok(org_id);
        }

        self.platform_client
            .current_org_id()
            .await
            .context("failed to derive org_id from authenticated platform context")
    }

    async fn replace_knowledge_doc_related(
        &self,
        pack: &Slug,
        doc: &Slug,
        related: &[KnowledgeDocRelatedDocument],
    ) -> Result<Vec<KnowledgeDocumentEdgeRecord>> {
        let related = related
            .iter()
            .map(|edge| KnowledgeDocEdgeReplaceItem {
                target_doc: edge.target_doc.as_str(),
                edge_type: edge.edge_type.as_str(),
                note: edge.note.as_deref(),
            })
            .collect::<Vec<_>>();
        let edges = self
            .platform_client
            .replace_knowledge_doc_edges(pack, doc, &related)
            .await?;
        Ok(edges
            .into_iter()
            .map(knowledge_edge_record_from_response)
            .collect())
    }

    async fn cached_or_remote_ability(&self, ability_ref: &Slug) -> Result<AbilityManifest> {
        let local = self
            .local_store
            .list_abilities()
            .await?
            .into_iter()
            .find(|ability| ability_matches_ref(ability, ability_ref));
        if let Some(ability) = local {
            return Ok(ability);
        }

        if let Some(ability) = self.read_only_ability(ability_ref) {
            return Ok(ability);
        }

        let Some(remote) = self
            .platform_client
            .fetch_ability_record(ability_ref)
            .await?
        else {
            return Err(anyhow!(
                "ability not found in local manifest: {}",
                ability_ref
            ));
        };

        let hydrated = self
            .decode_ability_prompt_record(remote)
            .await?
            .to_manifest();
        self.local_store
            .cache_resource(&ManifestResource::Ability(hydrated.clone()))
            .await?;
        Ok(hydrated)
    }

    async fn cached_local_agent(&self, agent: &Slug) -> Result<Option<AgentManifest>> {
        Ok(self
            .local_store
            .list_agents()
            .await?
            .into_iter()
            .find(|item| item.manifest_slug() == agent))
    }

    async fn cached_routine(&self, routine: &Slug) -> Result<RoutineManifest> {
        let routines = self.local_store.list_routines().await?;
        let candidates = routines
            .iter()
            .map(|item| item.manifest_slug().clone())
            .collect::<Vec<_>>();
        routines
            .into_iter()
            .find(|item| item.manifest_slug() == routine)
            .ok_or_else(|| routine_not_found_error(routine, &candidates))
    }

    async fn cached_local_routine(&self, routine: &Slug) -> Result<Option<RoutineManifest>> {
        Ok(self
            .local_store
            .list_routines()
            .await?
            .into_iter()
            .find(|item| item.manifest_slug() == routine))
    }

    async fn cached_council(&self, council: &Slug) -> Result<CouncilManifest> {
        self.local_store
            .list_councils()
            .await?
            .into_iter()
            .find(|item| item.manifest_slug() == council)
            .ok_or_else(|| anyhow!("council not found in local manifest: {council}"))
    }

    async fn cached_model(&self, model: &Slug) -> Result<ModelManifest> {
        self.local_store
            .list_models()
            .await?
            .into_iter()
            .find(|item| item.manifest_slug() == model)
            .ok_or_else(|| anyhow!("model not found in local manifest: {model}"))
    }

    async fn cached_local_context_block(
        &self,
        context_block: &Slug,
    ) -> Result<Option<ContextBlockManifest>> {
        Ok(self
            .local_store
            .list_context_blocks()
            .await?
            .into_iter()
            .find(|item| item.slug() == *context_block))
    }

    async fn cached_or_remote_domain(&self, domain_ref: &Slug) -> Result<DomainManifest> {
        let local = self
            .local_store
            .list_domains()
            .await?
            .into_iter()
            .find(|item| item.slug() == *domain_ref);
        if let Some(domain) = local {
            return Ok(domain);
        }

        if let Some(domain) = self.read_only_domain(domain_ref) {
            return Ok(domain);
        }

        let Some(remote) = self.platform_client.fetch_domain_record(domain_ref).await? else {
            return Err(anyhow!(
                "domain not found in local manifest: {}",
                domain_ref
            ));
        };

        let remote = self
            .decode_domain_prompt_record(remote)
            .await?
            .to_document();
        let hydrated = local_domain_from_document(remote);
        self.local_store
            .cache_resource(&ManifestResource::Domain(hydrated.clone()))
            .await?;
        Ok(hydrated)
    }

    async fn cached_local_domain(&self, domain_ref: &Slug) -> Result<Option<DomainManifest>> {
        Ok(self
            .local_store
            .list_domains()
            .await?
            .into_iter()
            .find(|item| item.manifest_slug() == domain_ref))
    }

    async fn cached_local_ability(&self, ability_ref: &Slug) -> Result<Option<AbilityManifest>> {
        Ok(self
            .local_store
            .list_abilities()
            .await?
            .into_iter()
            .find(|ability| ability_matches_ref(ability, ability_ref)))
    }

    async fn cached_project(&self, project: &Slug) -> Result<ProjectManifest> {
        self.local_store
            .list_projects()
            .await?
            .into_iter()
            .find(|item| item.slug == *project)
            .ok_or_else(|| anyhow!("project not found in local manifest: {project}"))
    }

    fn workspace_dir(&self) -> Result<&Path> {
        self.workspace_dir
            .as_deref()
            .ok_or_else(|| anyhow!("knowledge tools require a configured workspace_dir"))
    }

    fn library_root(&self) -> Result<PathBuf> {
        if let Some(library_dir) = &self.library_dir {
            return Ok(library_dir.clone());
        }
        Ok(self.workspace_dir()?.join("library"))
    }

    async fn cache_knowledge_pack(&self, pack: &KnowledgePackDocument) -> Result<()> {
        let library_root = self.library_root()?;
        ensure_library_knowledge_pack_cache(
            self.local_store.as_ref(),
            &library_root,
            LibraryKnowledgePackCacheEntry {
                slug: pack.slug.clone(),
                name: Some(pack.name.clone()),
                description: Some(pack.description.clone()),
                selector: pack.selector.clone(),
                version: pack.version.clone(),
                read_only: Some(pack.read_only),
                metadata: Some(serde_json::json!({})),
            },
        )
        .await?;
        Ok(())
    }

    async fn cache_knowledge_doc(
        &self,
        doc: &KnowledgeDocSummary,
        doc_id: Uuid,
        content: Option<&str>,
        edges: &[KnowledgeDocumentEdgeRecord],
        replace_edges: ReplaceDocumentEdges,
    ) -> Result<()> {
        let pack_slug = doc.pack.as_str();
        let library_root = self.library_root()?;
        ensure_library_knowledge_pack_cache(
            self.local_store.as_ref(),
            &library_root,
            LibraryKnowledgePackCacheEntry::from_slug(doc.pack.clone()),
        )
        .await?;
        let pack_dir = library_root.join(pack_slug);
        let now = chrono::Utc::now();
        let record = KnowledgeDocumentRecord {
            id: doc_id,
            org_id: Uuid::nil(),
            pack_id: Uuid::nil(),
            pack_slug: pack_slug.to_string(),
            slug: doc.slug.as_str().to_string(),
            filename: doc.filename.clone(),
            path: doc.path.clone(),
            title: doc.title.clone(),
            kind: doc.kind.clone(),
            summary: doc.summary.clone(),
            tags: doc.tags.clone(),
            content_type: doc.content_type.clone(),
            created_at: now,
            updated_at: chrono::DateTime::parse_from_rfc3339(&doc.updated_at)
                .map(|value| value.with_timezone(&chrono::Utc))
                .unwrap_or(now),
            edges: edges.to_vec(),
        };
        upsert_library_knowledge_entry_with_edges(&pack_dir, pack_slug, &record, replace_edges)?;
        if let Some(content) = content {
            write_library_document_content(
                &pack_dir,
                &record.library_doc_relative_path(),
                content,
            )?;
        }
        Ok(())
    }

    fn remove_cached_knowledge_doc(&self, pack: &Slug, doc: &Slug) -> Result<()> {
        let pack_dir = self.library_root()?.join(pack.as_str());
        let existing = library_knowledge_doc_relative_path(&pack_dir, doc);
        remove_library_knowledge_entry(&pack_dir, doc)?;
        if let Some(relative_path) = existing {
            let path = pack_dir.join("docs").join(relative_path);
            if path.exists() {
                std::fs::remove_file(&path)
                    .with_context(|| format!("Failed to delete {}", path.display()))?;
            }
        }
        Ok(())
    }
}

#[async_trait]
impl<L, E> AgentManifestBackend for PlatformManifestBackend<L, E>
where
    L: ManifestReader + ManifestWriter + Send + Sync,
    E: SensitivePayloadEncoder + Send + Sync,
{
    async fn list_agents(&self) -> Result<AgentsListResult> {
        let agents: Vec<AgentSummary> = self
            .merged_manifest()
            .await?
            .agents
            .into_iter()
            .map(|agent| AgentDocument::from(agent).summary)
            .collect();
        Ok(AgentsListResult { agents })
    }

    async fn get_agent(&self, params: AgentsGetParams) -> Result<AgentGetResult> {
        let agent = self
            .merged_manifest()
            .await?
            .agents
            .into_iter()
            .find(|agent| agent_matches_ref(agent, &params.agent))
            .ok_or_else(|| anyhow!("agent not found in local manifest: {}", params.agent))?;
        Ok(AgentGetResult {
            agent: AgentDocument::from(agent),
        })
    }

    async fn configure_agent(&self, params: AgentConfigureParams) -> Result<AgentConfigureResult> {
        let data = params.data;
        let existing_agent = self.cached_local_agent(&data.slug).await?;
        let object_id = match existing_agent.as_ref() {
            Some(_) => self.platform_object_id(PlatformResourceKind::Agent, &data.slug)?,
            None => Uuid::new_v4(),
        };
        let mut transport = AgentConfigureTransport {
            document: data.clone(),
            id: Some(object_id),
            encrypted_payload: None,
        };
        let mut resolved_prompt_config = None;
        if let Patch::Set(prompt_config) = data.prompt_config.as_ref() {
            let base_prompt_config = existing_agent
                .as_ref()
                .map(|agent| agent.prompt_config.clone())
                .unwrap_or_default();
            let merged_prompt_config =
                merge_prompt_config(&base_prompt_config, prompt_config.clone())?;
            let encrypted_payload = self
                .sensitive_payload_encoder
                .encode_payload(
                    self.local_manifest_org_id().await?,
                    object_id,
                    SensitiveContentKind::AgentPrompt.encrypted_object_type(),
                    &serde_json::to_value(&merged_prompt_config)?,
                )
                .await?
                .ok_or_else(|| anyhow!("agent prompt encryption produced no payload"))?;
            transport.encrypted_payload = Some(encrypted_payload);
            transport.document.prompt_config = Patch::Unchanged;
            resolved_prompt_config = Some(merged_prompt_config);
        }
        let configured = self
            .platform_client
            .configure_agent_record(&transport)
            .await?;
        // A submitted prompt patch is already merged locally before encryption, so
        // decrypt only when the response is the sole source of the current prompt.
        let configured = if resolved_prompt_config.is_some() {
            configured
        } else {
            self.decode_agent_prompt_record(configured).await?
        };
        let slug = Slug::parse(&configured.slug).with_context(|| {
            format!("platform returned invalid agent slug `{}`", configured.slug)
        })?;

        let mut local_agent = local_agent_from_record(configured.clone());
        if let Some(prompt_config) = resolved_prompt_config {
            local_agent.prompt_config = prompt_config;
        } else if (configured.prompt_config.is_none() || configured.encrypted_payload.is_some())
            && let Some(existing_agent) = existing_agent.as_ref()
        {
            local_agent.prompt_config = existing_agent.prompt_config.clone();
        }
        let agent_document = AgentDocument::from(local_agent.clone());
        self.local_store
            .upsert_resource(&ManifestResource::Agent(local_agent))
            .await?;
        self.record_platform_object_id(PlatformResourceKind::Agent, &slug, configured.id)?;

        Ok(AgentConfigureResult {
            agent: agent_document,
        })
    }
}

#[async_trait]
impl<L, E> AbilityManifestBackend for PlatformManifestBackend<L, E>
where
    L: ManifestReader + ManifestWriter + Send + Sync,
    E: SensitivePayloadEncoder + Send + Sync,
{
    async fn list_abilities(&self) -> Result<AbilitiesListResult> {
        let abilities = self
            .merged_manifest()
            .await?
            .abilities
            .into_iter()
            .map(|ability| AbilityDocument::from(ability).summary)
            .collect();
        Ok(AbilitiesListResult { abilities })
    }

    async fn get_ability(&self, params: AbilitiesGetParams) -> Result<AbilityGetResult> {
        let ability = self.cached_or_remote_ability(&params.ability).await?;
        Ok(AbilityGetResult {
            ability: AbilityDocument::from(ability),
        })
    }

    async fn configure_ability(
        &self,
        params: AbilityConfigureParams,
    ) -> Result<AbilityConfigureResult> {
        let data = params.data;
        let existing_ability = self.cached_local_ability(&data.slug).await?;
        let object_id = match existing_ability.as_ref() {
            Some(_) => self.platform_object_id(PlatformResourceKind::Ability, &data.slug)?,
            None => Uuid::new_v4(),
        };
        let submitted_prompt_config = match data.prompt_config.clone() {
            Patch::Unchanged => None,
            Patch::Set(prompt_config) => Some(prompt_config),
        };
        let mut transport = AbilityConfigureTransport {
            document: data,
            id: Some(object_id),
            encrypted_payload: None,
        };
        if let Some(prompt_config) = submitted_prompt_config.as_ref() {
            let encrypted_payload = self
                .sensitive_payload_encoder
                .encode_payload(
                    self.local_manifest_org_id().await?,
                    object_id,
                    SensitiveContentKind::AbilityPrompt.encrypted_object_type(),
                    &serde_json::json!(prompt_config),
                )
                .await?
                .ok_or_else(|| anyhow!("ability prompt encryption produced no payload"))?;
            transport.encrypted_payload = Some(encrypted_payload);
            transport.document.prompt_config = Patch::Unchanged;
        }

        let configured = self
            .platform_client
            .configure_ability_record(&transport)
            .await?;
        // A submitted prompt is already available locally, so decrypt only when
        // the platform response is the sole source of the current prompt.
        let configured = if submitted_prompt_config.is_some() {
            configured
        } else {
            self.decode_ability_prompt_record(configured).await?
        };
        let mut local_ability = configured.to_manifest();
        if let Some(prompt_config) = submitted_prompt_config {
            local_ability.prompt_config = prompt_config;
        } else if (configured.prompt_config.is_none() || configured.encrypted_payload.is_some())
            && let Some(existing_ability) = existing_ability.as_ref()
        {
            local_ability.prompt_config = existing_ability.prompt_config.clone();
        }
        let new_slug = local_ability.manifest_slug().clone();
        let ability_document = AbilityDocument::from(local_ability.clone());
        self.local_store
            .upsert_resource(&ManifestResource::Ability(local_ability))
            .await?;
        self.record_platform_object_id(
            PlatformResourceKind::Ability,
            &new_slug,
            configured.ability.id,
        )?;

        Ok(AbilityConfigureResult {
            ability: ability_document,
        })
    }
}

#[async_trait]
impl<L, E> CommandManifestBackend for PlatformManifestBackend<L, E>
where
    L: ManifestReader + ManifestWriter + Send + Sync,
    E: SensitivePayloadEncoder + Send + Sync,
{
    async fn list_commands(&self) -> Result<CommandsListResult> {
        let commands = self
            .merged_manifest()
            .await?
            .commands
            .into_iter()
            .map(CommandSummary::from)
            .collect();
        Ok(CommandsListResult { commands })
    }

    async fn get_command(&self, params: CommandsGetParams) -> Result<CommandGetResult> {
        let command_ref = params.command;
        let command = self
            .merged_manifest()
            .await?
            .commands
            .into_iter()
            .find(|command| command_matches_ref(command, &command_ref))
            .ok_or_else(|| anyhow!("command not found in local manifest: {command_ref}"))?;

        Ok(CommandGetResult { command })
    }

    async fn configure_command(
        &self,
        params: CommandConfigureParams,
    ) -> Result<CommandConfigureResult> {
        let data = params.data;
        let existing_command = self
            .local_store
            .load_manifest()
            .await?
            .commands
            .into_iter()
            .find(|command| command.manifest_slug() == &data.slug);

        if let Some(existing) = existing_command.as_ref()
            && (existing.read_only || existing.source_type != "native")
        {
            return Err(anyhow!("package-managed commands cannot be edited locally"));
        }

        let object_id = match existing_command.as_ref() {
            Some(_) => self.platform_object_id(PlatformResourceKind::Command, &data.slug)?,
            None => Uuid::new_v4(),
        };
        let submitted_content = match data.content.clone() {
            Patch::Unchanged => None,
            Patch::Set(content) => Some(content),
        };
        let mut transport = CommandConfigureTransport {
            document: data,
            id: Some(object_id),
            encrypted_payload: None,
        };
        if let Some(content) = submitted_content.as_ref() {
            let encrypted_payload = self
                .sensitive_payload_encoder
                .encode_payload(
                    self.local_manifest_org_id().await?,
                    object_id,
                    SensitiveContentKind::CommandContent.encrypted_object_type(),
                    &serde_json::json!(content),
                )
                .await?
                .ok_or_else(|| anyhow!("command content encryption produced no payload"))?;
            transport.encrypted_payload = Some(encrypted_payload);
            transport.document.content = Patch::Unchanged;
        }

        let (configured_id, mut local_command) = self
            .platform_client
            .configure_command_document(&transport)
            .await?;
        if let Some(content) = submitted_content {
            local_command.content = content;
        } else if let Some(existing) = existing_command {
            local_command.content = existing.content;
        }
        local_command.source_type = "native".to_string();
        local_command.read_only = false;

        self.local_store
            .upsert_resource(&ManifestResource::Command(local_command.clone()))
            .await?;
        self.record_platform_object_id(
            PlatformResourceKind::Command,
            local_command.manifest_slug(),
            configured_id,
        )?;

        Ok(CommandConfigureResult {
            command: local_command,
        })
    }
}

#[async_trait]
impl<L, E> DomainManifestBackend for PlatformManifestBackend<L, E>
where
    L: ManifestReader + ManifestWriter + Send + Sync,
    E: SensitivePayloadEncoder + Send + Sync,
{
    async fn list_domains(&self) -> Result<DomainsListResult> {
        let domains: Vec<DomainSummary> = self
            .merged_manifest()
            .await?
            .domains
            .into_iter()
            .map(|domain| DomainDocument::from(domain).summary)
            .collect();
        Ok(DomainsListResult { domains })
    }

    async fn get_domain(&self, params: DomainsGetParams) -> Result<DomainGetResult> {
        let domain = self.cached_or_remote_domain(&params.domain).await?;
        Ok(DomainGetResult {
            domain: DomainDocument::from(domain),
        })
    }

    async fn configure_domain(
        &self,
        params: DomainConfigureParams,
    ) -> Result<DomainConfigureResult> {
        let data = params.data;
        let existing_domain = self.cached_local_domain(&data.slug).await?;
        let object_id = match existing_domain.as_ref() {
            Some(_) => self.platform_object_id(PlatformResourceKind::Domain, &data.slug)?,
            None => Uuid::new_v4(),
        };
        let submitted_prompt_config = match data.prompt_config.clone() {
            Patch::Unchanged => None,
            Patch::Set(prompt_config) => Some(prompt_config),
        };
        let mut transport = DomainConfigureTransport {
            document: data,
            id: Some(object_id),
            encrypted_payload: None,
        };
        if let Some(prompt_config) = submitted_prompt_config.as_ref() {
            let encrypted_payload = self
                .sensitive_payload_encoder
                .encode_payload(
                    self.local_manifest_org_id().await?,
                    object_id,
                    SensitiveContentKind::DomainPrompt.encrypted_object_type(),
                    &serde_json::json!(prompt_config),
                )
                .await?
                .ok_or_else(|| anyhow!("domain prompt encryption produced no payload"))?;
            transport.encrypted_payload = Some(encrypted_payload);
            transport.document.prompt_config = Patch::Unchanged;
        }

        let configured = self
            .decode_domain_prompt_record(
                self.platform_client
                    .configure_domain_record(&transport)
                    .await?,
            )
            .await?
            .to_document();
        let mut local_domain = local_domain_from_document(configured);
        if let Some(prompt_config) = submitted_prompt_config {
            local_domain.prompt_config = prompt_config;
        } else if let Some(existing_domain) = existing_domain {
            local_domain.prompt_config = existing_domain.prompt_config;
        }
        let new_slug = local_domain.manifest_slug().clone();
        let domain_document = DomainDocument::from(local_domain.clone());
        self.local_store
            .upsert_resource(&ManifestResource::Domain(local_domain))
            .await?;
        self.record_platform_object_id(PlatformResourceKind::Domain, &new_slug, object_id)?;

        Ok(DomainConfigureResult {
            domain: domain_document,
        })
    }
}

#[async_trait]
impl<L, E> ProjectManifestBackend for PlatformManifestBackend<L, E>
where
    L: ManifestReader + ManifestWriter + Send + Sync,
    E: SensitivePayloadEncoder + Send + Sync,
{
    async fn list_projects(&self) -> Result<ProjectsListResult> {
        let projects: Vec<ProjectSummary> = self
            .merged_manifest()
            .await?
            .projects
            .into_iter()
            .map(|project| ProjectDocument::from(project).summary)
            .collect();
        Ok(ProjectsListResult { projects })
    }

    async fn get_project(&self, params: ProjectsGetParams) -> Result<ProjectGetResult> {
        let project = self
            .merged_manifest()
            .await?
            .projects
            .into_iter()
            .find(|project| project_matches_ref(project, &params.project))
            .ok_or_else(|| anyhow!("project not found in local manifest: {}", params.project))?;
        Ok(ProjectGetResult {
            project: ProjectDocument::from(project),
        })
    }

    async fn create_project(&self, params: ProjectCreateParams) -> Result<ProjectMutationResult> {
        let project_id = Uuid::new_v4();
        let created = self
            .platform_client
            .create_project_document(&params.data, Some(project_id))
            .await?;
        let local_project = ProjectManifest {
            name: created.summary.name.clone(),
            slug: created.summary.slug.clone(),
            description: created.summary.description.clone(),
            settings: created.settings.clone(),
        };
        self.local_store
            .upsert_resource(&ManifestResource::Project(local_project))
            .await?;
        Ok(ProjectMutationResult { project: created })
    }

    async fn update_project(&self, params: ProjectUpdateParams) -> Result<ProjectMutationResult> {
        let existing = self.cached_project(&params.project).await?;
        let merged = ProjectUpdateDocument {
            name: params.data.name.or_else(|| Some(existing.name.clone())),
            slug: params.data.slug.or_else(|| Some(existing.slug.clone())),
            description: Some(
                params
                    .data
                    .description
                    .unwrap_or_else(|| existing.description.clone()),
            ),
            repo_url: Some(params.data.repo_url.unwrap_or_else(|| {
                existing
                    .settings
                    .get("repo_url")
                    .and_then(|value| value.as_str())
                    .map(ToOwned::to_owned)
            })),
        };
        let updated = self
            .platform_client
            .update_project_document(&params.project, &merged)
            .await?;
        let local_project = ProjectManifest {
            name: updated.summary.name.clone(),
            slug: updated.summary.slug.clone(),
            description: updated.summary.description.clone(),
            settings: updated.settings.clone(),
        };
        self.local_store
            .upsert_resource(&ManifestResource::Project(local_project))
            .await?;
        Ok(ProjectMutationResult { project: updated })
    }

    async fn delete_project(&self, params: ProjectDeleteParams) -> Result<DeleteResult> {
        let existing = self.cached_project(&params.project).await?;
        self.platform_client
            .delete_project_document(&params.project)
            .await?;
        self.local_store
            .delete_resource(ManifestResourceKind::Project, existing.manifest_slug())
            .await?;
        Ok(DeleteResult { deleted: true })
    }
}

#[async_trait]
impl<L, E> LibraryManifestBackend for PlatformManifestBackend<L, E>
where
    L: ManifestReader + ManifestWriter + Send + Sync,
    E: SensitivePayloadEncoder + Send + Sync,
{
    async fn create_knowledge_pack(
        &self,
        params: KnowledgePackCreateParams,
    ) -> Result<KnowledgePackMutationResult> {
        let knowledge_pack = self
            .platform_client
            .create_knowledge_pack(&params.data)
            .await?;
        if let Err(error) = self.cache_knowledge_pack(&knowledge_pack).await {
            bail!(
                "knowledge pack '{}' was created on the platform, but local cache registration failed: {error}",
                knowledge_pack.slug
            );
        }
        Ok(KnowledgePackMutationResult { knowledge_pack })
    }

    async fn update_knowledge_pack(
        &self,
        params: KnowledgePackUpdateParams,
    ) -> Result<KnowledgePackMutationResult> {
        let knowledge_pack = self
            .platform_client
            .update_knowledge_pack(&params.pack, &params.data)
            .await?;
        if let Err(error) = self.cache_knowledge_pack(&knowledge_pack).await {
            bail!(
                "knowledge pack '{}' was updated on the platform, but local cache registration failed: {error}",
                knowledge_pack.slug
            );
        }
        Ok(KnowledgePackMutationResult { knowledge_pack })
    }

    async fn create_knowledge_doc(
        &self,
        params: KnowledgeDocCreateParams,
    ) -> Result<KnowledgeDocMutationResult> {
        let data = params.data;
        let doc_id = Uuid::new_v4();
        let encrypted_payload = self
            .sensitive_payload_encoder
            .encode_payload(
                self.local_manifest_org_id().await?,
                doc_id,
                SensitiveContentKind::DocumentContent.encrypted_object_type(),
                &serde_json::Value::String(data.content.clone()),
            )
            .await?;
        let knowledge_doc = self
            .platform_client
            .create_knowledge_doc(&data.pack, doc_id, &data, encrypted_payload)
            .await?;
        let edges = if data.related.is_empty() {
            Vec::new()
        } else {
            self.replace_knowledge_doc_related(&data.pack, &knowledge_doc.slug, &data.related)
                .await?
        };
        if let Err(error) = self
            .cache_knowledge_doc(
                &knowledge_doc,
                doc_id,
                Some(&data.content),
                &edges,
                ReplaceDocumentEdges::Yes,
            )
            .await
        {
            tracing::warn!(
                pack = %data.pack,
                slug = %knowledge_doc.slug,
                error = %error,
                "Failed to cache created knowledge document locally"
            );
        }
        self.record_knowledge_document_id(&data.pack, &knowledge_doc.slug, doc_id)?;
        Ok(KnowledgeDocMutationResult {
            knowledge_doc,
            edges,
        })
    }

    async fn update_knowledge_doc(
        &self,
        params: KnowledgeDocUpdateParams,
    ) -> Result<KnowledgeDocMutationResult> {
        let doc_id = match self.knowledge_document_object_id(&params.pack, &params.slug)? {
            Some(id) => id,
            None => {
                self.platform_client
                    .resolve_knowledge_doc_slug(&params.pack, &params.slug)
                    .await?
            }
        };
        let mut knowledge_doc = if let Some(content) = params.data.content.as_deref() {
            let encrypted_payload = self
                .sensitive_payload_encoder
                .encode_payload(
                    self.local_manifest_org_id().await?,
                    doc_id,
                    SensitiveContentKind::DocumentContent.encrypted_object_type(),
                    &serde_json::Value::String(content.to_string()),
                )
                .await?;
            self.platform_client
                .update_knowledge_doc_content(
                    &params.pack,
                    &params.slug,
                    content,
                    encrypted_payload,
                )
                .await?
        } else {
            self.platform_client
                .update_knowledge_doc_metadata(&params.pack, &params.slug, &params.data)
                .await?
        };

        if params.data.content.is_some()
            && (params.data.filename.is_some()
                || params.data.path.is_some()
                || params.data.title.is_some()
                || params.data.kind.is_some()
                || params.data.summary.is_some()
                || params.data.tags.is_some())
        {
            knowledge_doc = self
                .platform_client
                .update_knowledge_doc_metadata(&params.pack, &params.slug, &params.data)
                .await?;
        }

        let edges = if let Some(related) = params.data.related.as_deref() {
            self.replace_knowledge_doc_related(&params.pack, &params.slug, related)
                .await?
        } else {
            Vec::new()
        };
        let replace_edges = if params.data.related.is_some() {
            ReplaceDocumentEdges::Yes
        } else {
            ReplaceDocumentEdges::No
        };
        if let Err(error) = self
            .cache_knowledge_doc(
                &knowledge_doc,
                doc_id,
                params.data.content.as_deref(),
                &edges,
                replace_edges,
            )
            .await
        {
            tracing::warn!(
                pack = %params.pack,
                slug = %knowledge_doc.slug,
                error = %error,
                "Failed to cache updated knowledge document locally"
            );
        }

        self.record_knowledge_document_id(&params.pack, &knowledge_doc.slug, doc_id)?;
        Ok(KnowledgeDocMutationResult {
            knowledge_doc,
            edges,
        })
    }

    async fn delete_knowledge_doc(&self, params: KnowledgeDocDeleteParams) -> Result<DeleteResult> {
        self.platform_client
            .delete_knowledge_doc(&params.pack, &params.slug)
            .await?;
        if let Err(error) = self.remove_cached_knowledge_doc(&params.pack, &params.slug) {
            tracing::warn!(
                pack = %params.pack,
                slug = %params.slug,
                error = %error,
                "Failed to remove deleted knowledge document from local cache"
            );
        }
        self.remove_knowledge_document_id(&params.pack, &params.slug)?;
        Ok(DeleteResult { deleted: true })
    }
}

#[async_trait]
impl<L, E> RoutineManifestBackend for PlatformManifestBackend<L, E>
where
    L: ManifestReader + ManifestWriter + Send + Sync,
    E: SensitivePayloadEncoder + Send + Sync,
{
    async fn list_routines(&self) -> Result<RoutinesListResult> {
        let routines = self
            .merged_manifest()
            .await?
            .routines
            .into_iter()
            .map(|routine| RoutineDocument::from(routine).summary)
            .collect();
        Ok(RoutinesListResult { routines })
    }

    async fn get_routine(&self, params: RoutinesGetParams) -> Result<RoutineGetResult> {
        let local = self.cached_local_routine(&params.slug).await?;
        if local.is_none()
            && let Some(routine) = self.read_only_manifest.as_ref().and_then(|manifest| {
                manifest
                    .routines
                    .iter()
                    .find(|routine| routine_matches_ref(routine, &params.slug))
                    .cloned()
            })
        {
            return Ok(RoutineGetResult {
                routine: RoutineDocument::from(routine),
            });
        }

        let Some(remote) = self
            .platform_client
            .get_routine_record_optional(&params.slug)
            .await?
        else {
            let Some(routine) = local else {
                let candidates = self
                    .merged_manifest()
                    .await?
                    .routines
                    .into_iter()
                    .map(|routine| routine.slug)
                    .collect::<Vec<_>>();
                return Err(routine_not_found_error(&params.slug, &candidates));
            };
            return Ok(RoutineGetResult {
                routine: RoutineDocument::from(routine),
            });
        };

        let routine_id = remote.id;
        let mut routine = self
            .decode_routine_step_instruction_records(remote)
            .await?
            .to_document();
        merge_retained_routine_step_instructions(&mut routine, local.as_ref());

        self.local_store
            .cache_resource(&ManifestResource::Routine(local_routine_from_document(
                &routine,
            )))
            .await?;
        self.record_platform_object_id(
            PlatformResourceKind::Routine,
            &routine.summary.slug,
            routine_id,
        )?;

        Ok(RoutineGetResult { routine })
    }

    async fn configure_routine(
        &self,
        params: RoutineConfigureParams,
    ) -> Result<RoutineConfigureResult> {
        let mut data = params.data;
        if data.name.trim().is_empty() {
            return Err(anyhow!("name must not be blank"));
        }
        let old_slug = Some(data.slug.clone());
        let existing_record = self
            .platform_client
            .get_routine_record_optional(&data.slug)
            .await?;

        let mut retained_step_instructions = HashMap::new();
        if let Some(local) = self.cached_local_routine(&data.slug).await? {
            retained_step_instructions.extend(local.steps.into_iter().filter_map(|step| {
                step.config
                    .get("instructions")
                    .and_then(serde_json::Value::as_str)
                    .map(|instructions| (step.slug, instructions.to_string()))
            }));
        }
        if let Some(existing) = existing_record.as_ref() {
            for step in &existing.steps {
                let step_slug = Slug::derive(&step.slug);
                if retained_step_instructions.contains_key(&step_slug) {
                    continue;
                }
                let Some(payload) = step.encrypted_payload.as_ref() else {
                    continue;
                };
                if let Some(decoded) = self
                    .sensitive_payload_encoder
                    .decode_payload(payload)
                    .await?
                    && let Some(instructions) = decoded_routine_step_instructions(decoded)
                {
                    retained_step_instructions.insert(step_slug, instructions);
                }
            }
        }

        let mut graph = RoutineGraphInput {
            entry_steps: data.entry_steps,
            steps: data.steps,
            edges: data.edges,
        };
        preserve_existing_routine_step_state(&mut graph, existing_record.as_ref());
        let mut submitted_step_instructions = HashMap::new();
        let org_id = self.local_manifest_org_id().await?;
        for step in &mut graph.steps {
            let instructions = step
                .config
                .instructions()
                .map(str::trim)
                .filter(|value| !value.is_empty())
                .map(str::to_string);
            let Some(instructions) = instructions else {
                continue;
            };
            let step_id = step.id.unwrap_or_else(Uuid::new_v4);
            step.id = Some(step_id);
            submitted_step_instructions.insert(step.slug.clone(), instructions.clone());
            step.config.clear_instructions();
            let encrypted_payload = self
                .sensitive_payload_encoder
                .encode_payload(
                    org_id,
                    step_id,
                    SensitiveContentKind::RoutineStepInstructions.encrypted_object_type(),
                    &serde_json::json!({ "instructions": instructions }),
                )
                .await?
                .ok_or_else(|| {
                    anyhow!("routine step instructions encryption produced no payload")
                })?;
            step.encrypted_payload = Some(encrypted_payload);
        }
        data.entry_steps = graph.entry_steps;
        data.steps = graph.steps;
        data.edges = graph.edges;

        let configured = self.platform_client.configure_routine_record(&data).await?;
        let mut routine_document = configured.to_document();
        retained_step_instructions.extend(submitted_step_instructions);
        for (step_slug, instructions) in retained_step_instructions {
            if let Some(step) = routine_document
                .steps
                .iter_mut()
                .find(|step| step.slug == step_slug)
                && matches!(
                    step.step_type,
                    nenjo::manifest::RoutineStepType::Agent
                        | nenjo::manifest::RoutineStepType::Gate
                )
                && let Some(config) = step.config.as_object_mut()
            {
                config.insert(
                    "instructions".to_string(),
                    serde_json::Value::String(instructions),
                );
            }
        }
        let local_routine = local_routine_from_document(&routine_document);
        self.local_store
            .upsert_resource(&ManifestResource::Routine(local_routine))
            .await?;
        let new_slug = Slug::derive(&configured.slug);
        if let Some(old_slug) = old_slug.as_ref()
            && old_slug != &new_slug
        {
            self.local_store
                .delete_resource(ManifestResourceKind::Routine, old_slug)
                .await?;
            self.move_platform_object_id(PlatformResourceKind::Routine, old_slug, &new_slug)?;
        }
        self.record_platform_object_id(PlatformResourceKind::Routine, &new_slug, configured.id)?;
        Ok(RoutineConfigureResult {
            routine: routine_document,
        })
    }

    async fn delete_routine(&self, params: RoutineDeleteParams) -> Result<DeleteResult> {
        let existing = self.cached_routine(&params.slug).await?;
        self.platform_client
            .delete_routine_document(&params.slug)
            .await?;
        self.local_store
            .delete_resource(ManifestResourceKind::Routine, existing.manifest_slug())
            .await?;
        Ok(DeleteResult { deleted: true })
    }
}

#[async_trait]
impl<L, E> ModelManifestBackend for PlatformManifestBackend<L, E>
where
    L: ManifestReader + ManifestWriter + Send + Sync,
    E: SensitivePayloadEncoder + Send + Sync,
{
    async fn list_models(&self) -> Result<ModelsListResult> {
        let models = self
            .merged_manifest()
            .await?
            .models
            .into_iter()
            .map(|model| ModelDocument::from(model).summary)
            .collect();
        Ok(ModelsListResult { models })
    }

    async fn get_model(&self, params: ModelsGetParams) -> Result<ModelGetResult> {
        let model = self
            .merged_manifest()
            .await?
            .models
            .into_iter()
            .find(|model| model_matches_ref(model, &params.model))
            .ok_or_else(|| anyhow!("model not found in local manifest: {}", params.model))?;
        Ok(ModelGetResult {
            model: ModelDocument::from(model),
        })
    }

    async fn create_model(&self, params: ModelCreateParams) -> Result<ModelMutationResult> {
        let created = self
            .platform_client
            .create_model_document(&params.data)
            .await?;
        let local_model = ModelManifest {
            name: created.summary.name.clone(),
            slug: created.summary.slug.clone(),
            description: created.summary.description.clone(),
            model: created.summary.model.clone(),
            model_provider: created.summary.model_provider.clone(),
            temperature: created.temperature,
            context_window: created.context_window,
            estimated_bytes_per_token: None,
            base_url: created.base_url.clone(),
            native_tools: created.native_tools.clone(),
            capabilities: Vec::new(),
            input_modalities: Vec::new(),
            output_modalities: Vec::new(),
            execution_modes: Vec::new(),
        };
        self.local_store
            .upsert_resource(&ManifestResource::Model(local_model))
            .await?;
        Ok(ModelMutationResult { model: created })
    }

    async fn update_model(&self, params: ModelUpdateParams) -> Result<ModelMutationResult> {
        let existing = self.cached_model(&params.model).await?;
        let merged = ModelUpdateDocument {
            name: params.data.name.or_else(|| Some(existing.name.clone())),
            description: Some(
                params
                    .data
                    .description
                    .unwrap_or_else(|| existing.description.clone()),
            ),
            model: params.data.model.or_else(|| Some(existing.model.clone())),
            model_provider: params
                .data
                .model_provider
                .or_else(|| Some(existing.model_provider.clone())),
            temperature: params.data.temperature.or(existing.temperature),
            context_window: Some(
                params
                    .data
                    .context_window
                    .unwrap_or(existing.context_window),
            ),
            base_url: Some(params.data.base_url.unwrap_or(existing.base_url.clone())),
            native_tools: params
                .data
                .native_tools
                .or_else(|| Some(existing.native_tools.clone())),
        };
        let updated = self
            .platform_client
            .update_model_document(&params.model, &merged)
            .await?;
        let local_model = ModelManifest {
            name: updated.summary.name.clone(),
            slug: updated.summary.slug.clone(),
            description: updated.summary.description.clone(),
            model: updated.summary.model.clone(),
            model_provider: updated.summary.model_provider.clone(),
            temperature: updated.temperature,
            context_window: updated.context_window,
            estimated_bytes_per_token: None,
            base_url: updated.base_url.clone(),
            native_tools: updated.native_tools.clone(),
            capabilities: Vec::new(),
            input_modalities: Vec::new(),
            output_modalities: Vec::new(),
            execution_modes: Vec::new(),
        };
        self.local_store
            .upsert_resource(&ManifestResource::Model(local_model))
            .await?;
        Ok(ModelMutationResult { model: updated })
    }

    async fn delete_model(&self, params: ModelDeleteParams) -> Result<DeleteResult> {
        let existing = self.cached_model(&params.model).await?;
        self.platform_client
            .delete_model_document(&params.model)
            .await?;
        self.local_store
            .delete_resource(ManifestResourceKind::Model, existing.manifest_slug())
            .await?;
        Ok(DeleteResult { deleted: true })
    }
}

#[async_trait]
impl<L, E> CouncilManifestBackend for PlatformManifestBackend<L, E>
where
    L: ManifestReader + ManifestWriter + Send + Sync,
    E: SensitivePayloadEncoder + Send + Sync,
{
    async fn list_councils(&self) -> Result<CouncilsListResult> {
        let councils = self
            .merged_manifest()
            .await?
            .councils
            .into_iter()
            .map(|council| CouncilDocument::from(council).summary)
            .collect();
        Ok(CouncilsListResult { councils })
    }

    async fn get_council(&self, params: CouncilsGetParams) -> Result<CouncilGetResult> {
        let council = self
            .merged_manifest()
            .await?
            .councils
            .into_iter()
            .find(|council| council_matches_ref(council, &params.council))
            .ok_or_else(|| anyhow!("council not found in local manifest: {}", params.council))?;
        Ok(CouncilGetResult {
            council: CouncilDocument::from(council),
        })
    }

    async fn create_council(&self, params: CouncilCreateParams) -> Result<CouncilMutationResult> {
        let leader_agent = params.data.leader_agent.clone();
        let mut members = Vec::with_capacity(params.data.members.len());
        for member in &params.data.members {
            members.push(CouncilCreateMemberApiBody {
                agent: member.agent.clone(),
                priority: member.priority,
                config: member.config.clone(),
            });
        }
        let body = CouncilCreateApiBody {
            slug: params.data.slug,
            name: params.data.name,
            description: params.data.description,
            leader_agent: params.data.leader_agent,
            delegation_strategy: params.data.delegation_strategy,
            config: params.data.config,
            members,
        };
        let mut created = self.platform_client.create_council_document(&body).await?;
        created.summary.leader_agent = leader_agent;
        let local_council = local_council_from_document(&created);
        self.local_store
            .upsert_resource(&ManifestResource::Council(local_council))
            .await?;
        Ok(CouncilMutationResult { council: created })
    }

    async fn update_council(&self, params: CouncilUpdateParams) -> Result<CouncilMutationResult> {
        let existing = self.cached_council(&params.council).await?;
        let merged = CouncilUpdateDocument {
            name: params.data.name.or_else(|| Some(existing.name.clone())),
            description: params.data.description,
            delegation_strategy: params
                .data
                .delegation_strategy
                .or(Some(existing.delegation_strategy)),
            config: params.data.config,
        };
        let mut updated = self
            .platform_client
            .update_council_document(&params.council, &merged)
            .await?;
        updated.summary.leader_agent = existing.leader_agent;
        let local_council = local_council_from_document(&updated);
        self.local_store
            .upsert_resource(&ManifestResource::Council(local_council))
            .await?;
        Ok(CouncilMutationResult { council: updated })
    }

    async fn add_council_member(
        &self,
        params: CouncilAddMemberParams,
    ) -> Result<CouncilMutationResult> {
        let existing = self.cached_council(&params.council).await?;
        let member = CouncilCreateMemberApiBody {
            agent: params.data.agent,
            priority: params.data.priority,
            config: params.data.config,
        };
        let mut updated = self
            .platform_client
            .add_council_member_document(&params.council, &member)
            .await?;
        updated.summary.leader_agent = existing.leader_agent;
        let local_council = local_council_from_document(&updated);
        self.local_store
            .upsert_resource(&ManifestResource::Council(local_council))
            .await?;
        Ok(CouncilMutationResult { council: updated })
    }

    async fn update_council_member(
        &self,
        params: CouncilUpdateMemberParams,
    ) -> Result<CouncilMutationResult> {
        if params.data.is_empty() {
            bail!("council member update requires at least one field");
        }
        let existing = self.cached_council(&params.council).await?;
        let mut updated = self
            .platform_client
            .update_council_member_document(&params.council, &params.agent, &params.data)
            .await?;
        updated.summary.leader_agent = existing.leader_agent;
        let local_council = local_council_from_document(&updated);
        self.local_store
            .upsert_resource(&ManifestResource::Council(local_council))
            .await?;
        Ok(CouncilMutationResult { council: updated })
    }

    async fn remove_council_member(
        &self,
        params: CouncilRemoveMemberParams,
    ) -> Result<CouncilMutationResult> {
        let existing = self.cached_council(&params.council).await?;
        let mut updated = self
            .platform_client
            .remove_council_member_document(&params.council, &params.agent)
            .await?;
        updated.summary.leader_agent = existing.leader_agent;
        let local_council = local_council_from_document(&updated);
        self.local_store
            .upsert_resource(&ManifestResource::Council(local_council))
            .await?;
        Ok(CouncilMutationResult { council: updated })
    }

    async fn delete_council(&self, params: CouncilDeleteParams) -> Result<DeleteResult> {
        let existing = self.cached_council(&params.council).await?;
        self.platform_client
            .delete_council_document(&params.council)
            .await?;
        self.local_store
            .delete_resource(ManifestResourceKind::Council, existing.manifest_slug())
            .await?;
        Ok(DeleteResult { deleted: true })
    }
}

#[async_trait]
impl<L, E> ContextBlockManifestBackend for PlatformManifestBackend<L, E>
where
    L: ManifestReader + ManifestWriter + Send + Sync,
    E: SensitivePayloadEncoder + Send + Sync,
{
    async fn list_context_blocks(&self) -> Result<ContextBlocksListResult> {
        let context_blocks: Vec<ContextBlockSummary> = self
            .merged_manifest()
            .await?
            .context_blocks
            .into_iter()
            .map(|context_block| ContextBlockDocument::from(context_block).summary)
            .collect();
        Ok(ContextBlocksListResult { context_blocks })
    }

    async fn get_context_block(
        &self,
        params: ContextBlocksGetParams,
    ) -> Result<ContextBlockGetResult> {
        let context_block = self
            .merged_manifest()
            .await?
            .context_blocks
            .into_iter()
            .find(|context_block| context_block_matches_ref(context_block, &params.context_block))
            .ok_or_else(|| {
                anyhow!(
                    "context block not found in local manifest: {}",
                    params.context_block
                )
            })?;
        Ok(ContextBlockGetResult {
            context_block: ContextBlockDocument::from(context_block),
        })
    }

    async fn configure_context_block(
        &self,
        params: ContextBlockConfigureParams,
    ) -> Result<ContextBlockConfigureResult> {
        let data = params.data;
        let existing_context_block = self.cached_local_context_block(&data.slug).await?;
        let object_id = match existing_context_block.as_ref() {
            Some(_) => self.platform_object_id(PlatformResourceKind::ContextBlock, &data.slug)?,
            None => Uuid::new_v4(),
        };
        let submitted_template = match data.template.clone() {
            Patch::Unchanged => None,
            Patch::Set(template) => Some(template),
        };
        let fallback_template = existing_context_block
            .as_ref()
            .map(|item| item.template.clone())
            .unwrap_or_default();
        let mut transport = ContextBlockConfigureTransport {
            document: data,
            id: Some(object_id),
            encrypted_payload: None,
        };
        if let Some(template) = submitted_template.as_ref() {
            let encrypted_payload = self
                .sensitive_payload_encoder
                .encode_payload(
                    self.local_manifest_org_id().await?,
                    object_id,
                    SensitiveContentKind::ContextBlockContent.encrypted_object_type(),
                    &serde_json::json!(template),
                )
                .await?
                .ok_or_else(|| anyhow!("context block template encryption produced no payload"))?;
            transport.encrypted_payload = Some(encrypted_payload);
            transport.document.template = Patch::Unchanged;
        }

        let configured = self
            .platform_client
            .configure_context_block_record(&transport)
            .await?;
        // A submitted template is already available locally, so decrypt only when
        // the platform response is the sole source of the current template.
        let configured = if submitted_template.is_some() {
            configured
        } else {
            self.decode_context_block_content_record(configured).await?
        };
        let template = submitted_template.unwrap_or_else(|| {
            if configured.encrypted_payload.is_none() {
                configured.template.clone().unwrap_or(fallback_template)
            } else {
                fallback_template
            }
        });
        let local_context_block = configured.block.to_manifest(template);
        let new_slug = local_context_block.manifest_slug().clone();
        let context_block_document = ContextBlockDocument::from(local_context_block.clone());
        self.local_store
            .upsert_resource(&ManifestResource::ContextBlock(local_context_block))
            .await?;
        self.record_platform_object_id(
            PlatformResourceKind::ContextBlock,
            &new_slug,
            configured.block.id,
        )?;

        Ok(ContextBlockConfigureResult {
            context_block: context_block_document,
        })
    }
}

#[cfg(test)]
mod tests {
    use std::sync::Arc;

    use serde_json::json;
    use tempfile::{TempDir, tempdir};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    use nenjo::manifest::ProjectManifest;
    use nenjo::manifest::local::LocalManifestStore;
    use nenjo::{ManifestResource, ManifestWriter};

    use super::*;

    #[test]
    fn nearest_slug_prefers_closer_edit_distance_over_suffix_match() {
        assert_eq!(
            nearest_slug("nightlytest", &["test", "nightly-test"]),
            Some("nightly-test")
        );
        assert_eq!(
            nearest_slug("build", &["nightly-build"]),
            Some("nightly-build")
        );
    }

    #[test]
    fn domain_reference_requires_canonical_manifest_slug() {
        let domain = DomainManifest {
            slug: Slug::derive("nenjo-ai-packages-browser-domain"),
            name: "Browser Domain".to_string(),
            path: String::new(),
            description: None,
            command: "#browser".to_string(),
            platform_scopes: Vec::new(),
            abilities: Vec::new(),
            mcp_servers: Vec::new(),
            script_tools: Vec::new(),
            media: Vec::new(),
            prompt_config: Default::default(),
        };

        assert!(domain_matches_ref(&domain, &domain.slug));
        assert!(!domain_matches_ref(&domain, &Slug::derive(&domain.name)));
    }

    #[test]
    fn existing_routine_step_state_is_preserved_by_slug() {
        let now = chrono::Utc::now();
        let org_id = Uuid::new_v4();
        let routine_id = Uuid::new_v4();
        let step_id = Uuid::new_v4();
        let encrypted_payload = json!({
            "object_id": step_id,
            "object_type": "routine.step.instructions",
            "ciphertext": "existing"
        });
        let existing = RoutineRecord {
            id: routine_id,
            org_id,
            project_id: None,
            slug: "dashboard-routine".to_string(),
            name: "Dashboard Routine".to_string(),
            description: None,
            is_default: false,
            step_count: 1,
            entry_steps: vec!["draft".to_string()],
            encrypted_payload: None,
            steps: vec![crate::manifest_contract::RoutineStepRecord {
                id: step_id,
                routine_id,
                slug: "draft".to_string(),
                routine: "dashboard-routine".to_string(),
                name: "Draft".to_string(),
                step_type: "agent".to_string(),
                council_id: None,
                council: None,
                agent_id: None,
                agent: Some("writer".to_string()),
                lambda_id: None,
                config: json!({}),
                encrypted_payload: Some(encrypted_payload.clone()),
                position_x: 120.0,
                position_y: 240.0,
                order_index: 0,
                created_at: now,
                updated_at: now,
            }],
            edges: Vec::new(),
            last_run_at: None,
            next_run_at: None,
            created_by: None,
            created_at: now,
            updated_at: now,
        };
        let mut graph = RoutineGraphInput {
            entry_steps: vec![Slug::derive("draft")],
            steps: vec![RoutineStepInput {
                id: None,
                slug: Slug::derive("draft"),
                name: "Draft".to_string(),
                step_type: nenjo::manifest::RoutineStepType::Agent,
                council: None,
                agent: Some(Slug::derive("writer")),
                config: RoutineStepConfigInput::default(),
                encrypted_payload: None,
                position_x: None,
                position_y: None,
                order_index: 0,
            }],
            edges: Vec::new(),
        };

        preserve_existing_routine_step_state(&mut graph, Some(&existing));

        let step = &graph.steps[0];
        assert_eq!(step.id, Some(step_id));
        assert_eq!(step.encrypted_payload.as_ref(), Some(&encrypted_payload));
        assert_eq!(step.position_x, Some(120.0));
        assert_eq!(step.position_y, Some(240.0));
    }

    #[derive(Debug)]
    struct RecordedRequest {
        method: String,
        path: String,
        body: String,
    }

    #[derive(Debug, Clone, Default)]
    struct TestSensitivePayloadEncoder;

    #[async_trait::async_trait]
    impl SensitivePayloadEncoder for TestSensitivePayloadEncoder {
        async fn encode_payload(
            &self,
            _account_id: Uuid,
            object_id: Uuid,
            object_type: &str,
            _payload: &serde_json::Value,
        ) -> Result<Option<serde_json::Value>> {
            Ok(Some(json!({
                "object_id": object_id,
                "object_type": object_type,
                "ciphertext": "encrypted-test-payload",
                "encryption_scope": "org"
            })))
        }

        async fn decode_payload(
            &self,
            payload: &serde_json::Value,
        ) -> Result<Option<serde_json::Value>> {
            match payload
                .get("object_type")
                .and_then(serde_json::Value::as_str)
            {
                Some("manifest.agent.prompt") => Ok(Some(json!({
                    "system_prompt": "DECODED_AGENT_SYSTEM_PROMPT_123",
                    "developer_prompt": "DECODED_AGENT_DEVELOPER_PROMPT_456",
                    "memory_profile": {}
                }))),
                Some("manifest.ability.prompt") => Ok(Some(json!({
                    "developer_prompt": "DECODED_ABILITY_PROMPT_123"
                }))),
                Some("manifest.domain.prompt") => Ok(Some(json!({
                    "developer_prompt_addon": "DECODED_DOMAIN_PROMPT_123"
                }))),
                Some("manifest.context_block.content") => {
                    Ok(Some(json!("DECODED_CONTEXT_TEMPLATE_123")))
                }
                Some("routine.step.instructions") => Ok(Some(json!({
                    "instructions": "DECODED_ROUTINE_STEP_INSTRUCTIONS_123"
                }))),
                _ => Ok(None),
            }
        }
    }

    async fn library_backend_fixture() -> Result<(
        PlatformManifestBackend<LocalManifestStore, NoopSensitivePayloadEncoder>,
        Uuid,
        String,
        TempDir,
    )> {
        let temp = tempdir()?;
        let manifests_dir = temp.path().join("manifests");
        let workspace_dir = temp.path().join("workspace");
        let project_id = Uuid::new_v4();
        let pack_slug = "graph-eval";
        let library_dir = workspace_dir.join("library").join(pack_slug);
        std::fs::create_dir_all(library_dir.join("docs"))?;

        let store = Arc::new(LocalManifestStore::new(manifests_dir));
        store
            .upsert_resource(&ManifestResource::Project(ProjectManifest {
                name: "Graph Eval".to_string(),
                slug: Slug::derive(pack_slug),
                description: None,
                settings: json!({}),
            }))
            .await?;

        let overview_path = format!("library://{pack_slug}/docs/overview.md");
        let routine_path = format!("library://{pack_slug}/docs/routine.md");
        let gate_path = format!("library://{pack_slug}/docs/gate.md");
        let unrelated_path = format!("library://{pack_slug}/docs/unrelated.md");
        let manifest = json!({
            "pack_id": format!("library-knowledge-{pack_slug}"),
            "version": "1",
            "schema_version": 1,
            "root_uri": format!("library://{pack_slug}/"),
            "synced_at": "2026-01-01T00:00:00Z",
            "docs": [
                {
                    "id": "overview",
                    "selector": overview_path,
                    "source_path": "docs/overview.md",
                    "title": "Overview",
                    "summary": "Library overview",
                    "kind": "guide",
                    "tags": ["domain:library"],
                    "related": [
                        {
                            "type": "references",
                            "target": routine_path,
                            "description": "Overview references routine design"
                        }
                    ]
                },
                {
                    "id": "routine",
                    "selector": routine_path,
                    "source_path": "docs/routine.md",
                    "title": "Routine",
                    "summary": "Routine design",
                    "kind": "guide",
                    "tags": ["resource:routine"],
                    "related": [
                        {
                            "type": "depends_on",
                            "target": gate_path,
                            "description": "Routine depends on gate design"
                        }
                    ]
                },
                {
                    "id": "gate",
                    "selector": gate_path,
                    "source_path": "docs/gate.md",
                    "title": "Gate",
                    "summary": "Gate design",
                    "kind": "reference",
                    "tags": ["resource:gate"],
                    "related": []
                },
                {
                    "id": "unrelated",
                    "selector": unrelated_path,
                    "source_path": "docs/unrelated.md",
                    "title": "Unrelated",
                    "summary": "Unrelated document",
                    "kind": "reference",
                    "tags": ["domain:other"],
                    "related": []
                }
            ]
        });
        std::fs::write(
            library_dir.join(crate::library_knowledge::LIBRARY_KNOWLEDGE_MANIFEST_FILENAME),
            serde_json::to_vec_pretty(&manifest)?,
        )?;

        for filename in ["overview.md", "routine.md", "gate.md", "unrelated.md"] {
            std::fs::write(
                library_dir.join("docs").join(filename),
                format!("# {filename}\n"),
            )?;
        }

        let client = PlatformManifestClient::new("http://localhost:9", "test")?;
        let backend = PlatformManifestBackend::new(store, client, NoopSensitivePayloadEncoder)
            .with_workspace_dir(workspace_dir);

        Ok((backend, project_id, pack_slug.to_string(), temp))
    }

    async fn read_request(stream: &mut tokio::net::TcpStream) -> Result<RecordedRequest> {
        let mut buffer = Vec::new();
        let header_end = loop {
            let mut chunk = [0_u8; 1024];
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                anyhow::bail!("connection closed before request headers completed");
            }
            buffer.extend_from_slice(&chunk[..read]);
            if let Some(pos) = buffer.windows(4).position(|window| window == b"\r\n\r\n") {
                break pos + 4;
            }
        };

        let headers = String::from_utf8_lossy(&buffer[..header_end]);
        let request_line = headers
            .lines()
            .next()
            .ok_or_else(|| anyhow!("missing request line"))?;
        let mut parts = request_line.split_whitespace();
        let method = parts.next().unwrap_or_default().to_string();
        let path = parts.next().unwrap_or_default().to_string();
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse::<usize>().ok())
                    .flatten()
            })
            .unwrap_or(0);

        let body_start = header_end;
        while buffer.len() < body_start + content_length {
            let mut chunk = vec![0_u8; body_start + content_length - buffer.len()];
            let read = stream.read(&mut chunk).await?;
            if read == 0 {
                break;
            }
            buffer.extend_from_slice(&chunk[..read]);
        }

        Ok(RecordedRequest {
            method,
            path,
            body: String::from_utf8_lossy(&buffer[body_start..body_start + content_length])
                .to_string(),
        })
    }

    fn response(status: &str, body: serde_json::Value) -> String {
        let body = body.to_string();
        format!(
            "HTTP/1.1 {status}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
            body.len()
        )
    }

    async fn spawn_single_request_server(
        expected_method: &'static str,
        expected_path: &'static str,
        status: &'static str,
        response_body: serde_json::Value,
    ) -> Result<(
        String,
        tokio::task::JoinHandle<Result<Vec<RecordedRequest>>>,
    )> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let base_url = format!("http://{address}");
        let handle = tokio::spawn(async move {
            let mut requests = Vec::new();
            let (mut stream, _) = listener.accept().await?;
            let request = read_request(&mut stream).await?;
            let body = match (request.method.as_str(), request.path.as_str()) {
                (method, path) if method == expected_method && path == expected_path => {
                    response(status, response_body)
                }
                _ => response("404 Not Found", json!({ "error": "not found" })),
            };
            stream.write_all(body.as_bytes()).await?;
            requests.push(request);
            Ok(requests)
        });
        Ok((base_url, handle))
    }

    async fn spawn_request_sequence_server(
        expected: Vec<(&'static str, &'static str, &'static str, serde_json::Value)>,
    ) -> Result<(
        String,
        tokio::task::JoinHandle<Result<Vec<RecordedRequest>>>,
    )> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let base_url = format!("http://{address}");
        let handle = tokio::spawn(async move {
            let mut requests = Vec::new();
            for (expected_method, expected_path, status, response_body) in expected {
                let (mut stream, _) = listener.accept().await?;
                let request = read_request(&mut stream).await?;
                let body = match (request.method.as_str(), request.path.as_str()) {
                    (method, path) if method == expected_method && path == expected_path => {
                        response(status, response_body)
                    }
                    _ => response("404 Not Found", json!({ "error": "not found" })),
                };
                stream.write_all(body.as_bytes()).await?;
                requests.push(request);
            }
            Ok(requests)
        });
        Ok((base_url, handle))
    }

    async fn spawn_knowledge_update_server(
        pack_id: Uuid,
        doc_id: Uuid,
        target_doc_id: Uuid,
    ) -> Result<(
        String,
        tokio::task::JoinHandle<Result<Vec<RecordedRequest>>>,
    )> {
        let org_id = Uuid::new_v4();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let base_url = format!("http://{address}");
        let handle = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..4 {
                let (mut stream, _) = listener.accept().await?;
                let request = read_request(&mut stream).await?;
                let body = match (request.method.as_str(), request.path.as_str()) {
                    ("GET", "/api/v1/knowledge") => response(
                        "200 OK",
                        json!([{
                            "id": pack_id,
                            "slug": "test-pack",
                            "name": "Test Pack",
                            "description": null,
                            "selector": null,
                            "version": null
                        }]),
                    ),
                    ("GET", "/api/v1/knowledge/test-pack/items") => response(
                        "200 OK",
                        json!([
                            {
                                "id": doc_id,
                                "org_id": org_id,
                                "pack_id": pack_id,
                                "slug": "guide",
                                "filename": "guide.md",
                                "path": "docs/guide.md",
                                "title": "Guide",
                                "kind": "guide",
                                "summary": "Guide",
                                "tags": ["core"],
                                "content_type": "text/plain",
                                "created_at": "2026-05-23T00:00:00Z",
                                "updated_at": "2026-05-23T00:00:00Z"
                            },
                            {
                                "id": target_doc_id,
                                "org_id": org_id,
                                "pack_id": pack_id,
                                "slug": "target",
                                "filename": "target.md",
                                "path": "docs/target.md",
                                "title": "Target",
                                "kind": "guide",
                                "summary": "Target",
                                "tags": [],
                                "content_type": "text/plain",
                                "created_at": "2026-05-23T00:00:00Z",
                                "updated_at": "2026-05-23T00:00:00Z"
                            }
                        ]),
                    ),
                    ("PUT", "/api/v1/knowledge/test-pack/items/guide/content") => response(
                        "200 OK",
                        json!({
                            "id": doc_id,
                            "org_id": org_id,
                            "pack_id": pack_id,
                            "slug": "guide",
                            "filename": "guide.md",
                            "path": "docs/guide.md",
                            "title": "Guide",
                            "kind": "guide",
                            "summary": "Updated guide",
                            "tags": ["core"],
                            "content_type": "text/plain",
                            "created_at": "2026-05-23T00:00:00Z",
                            "updated_at": "2026-05-23T00:00:00Z"
                        }),
                    ),
                    ("PATCH", "/api/v1/knowledge/test-pack/items/guide") => response(
                        "200 OK",
                        json!({
                            "id": doc_id,
                            "org_id": org_id,
                            "pack_id": pack_id,
                            "slug": "guide",
                            "filename": "guide.md",
                            "path": "docs/guide.md",
                            "title": "Guide",
                            "kind": "guide",
                            "summary": "Updated guide",
                            "tags": ["core"],
                            "content_type": "text/markdown",
                            "created_at": "2026-05-23T00:00:00Z",
                            "updated_at": "2026-05-23T00:01:00Z"
                        }),
                    ),
                    ("PUT", "/api/v1/knowledge/test-pack/items/guide/edges") => response(
                        "200 OK",
                        json!([{
                            "id": Uuid::new_v4(),
                            "org_id": Uuid::new_v4(),
                            "source_item_id": doc_id,
                            "source_doc": "guide",
                            "target_item_id": target_doc_id,
                            "target_doc": "target",
                            "edge_type": "references",
                            "note": "see target",
                            "created_at": "2026-05-23T00:02:00Z",
                            "updated_at": "2026-05-23T00:02:00Z"
                        }]),
                    ),
                    _ => response("404 Not Found", json!({ "error": "not found" })),
                };
                stream.write_all(body.as_bytes()).await?;
                requests.push(request);
            }
            Ok(requests)
        });
        Ok((base_url, handle))
    }

    #[tokio::test]
    async fn configure_agent_sends_only_encrypted_prompt_payload() {
        let temp = tempdir().unwrap();
        let store = Arc::new(LocalManifestStore::new(temp.path().join("manifests")));
        let org_id = Uuid::new_v4();
        let agent_id = Uuid::new_v4();
        let (base_url, server) = spawn_single_request_server(
            "POST",
            "/api/v1/agents/configure",
            "201 Created",
            json!({
                "id": agent_id,
                "org_id": org_id,
                "slug": "reviewer",
                "name": "Reviewer",
                "description": null,
                "color": "#0EA5E9",
                "model": null,
                "model_id": null,
                "model_name": null,
                "domains": [],
                "platform_scopes": [],
                "mcp_servers": [],
                "script_tools": [],
                "abilities": [],
                "prompt_locked": false,
                "source_type": "native",
                "read_only": false,
                "metadata": {},
                "encrypted_payload": {
                    "account_id": org_id,
                    "encryption_scope": "org",
                    "object_id": agent_id,
                    "object_type": "manifest.agent.prompt",
                    "algorithm": "AES-256-GCM",
                    "key_version": 1,
                    "nonce": "nonce",
                    "ciphertext": "encrypted-test-payload"
                },
                "created_by": null,
                "created_at": "2026-05-23T00:00:00Z",
                "updated_at": "2026-05-23T00:00:00Z"
            }),
        )
        .await
        .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend = PlatformManifestBackend::new(store, client, TestSensitivePayloadEncoder)
            .with_cached_org_id(Some(org_id));

        let prompt_patch = json!({
            "developer_prompt": "Sensitive agent prompt"
        });
        let configured = backend
            .configure_agent(AgentConfigureParams {
                data: serde_json::from_value(json!({
                    "slug": "reviewer",
                    "name": "Reviewer",
                    "prompt_config": prompt_patch
                }))
                .unwrap(),
            })
            .await
            .unwrap();

        assert_eq!(
            configured.agent.prompt_config.developer_prompt,
            "Sensitive agent prompt"
        );
        let requests = server.await.unwrap().unwrap();
        let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert!(body.get("prompt_config").is_none());
        assert!(body.get("encrypted_payload").is_some());
        assert!(!requests[0].body.contains("Sensitive agent prompt"));
    }

    #[tokio::test]
    async fn configure_agent_returns_full_decrypted_agent_after_metadata_patch() {
        let temp = tempdir().unwrap();
        let store = Arc::new(LocalManifestStore::new(temp.path().join("manifests")));
        let org_id = Uuid::new_v4();
        let agent_id = Uuid::new_v4();
        let (base_url, server) = spawn_single_request_server(
            "POST",
            "/api/v1/agents/configure",
            "200 OK",
            json!({
                "id": agent_id,
                "org_id": org_id,
                "slug": "reviewer",
                "name": "Reviewer",
                "description": "Reviews implementation quality",
                "color": "#0EA5E9",
                "model": "ornith-qwen",
                "model_id": Uuid::new_v4(),
                "model_name": "Ornith Qwen",
                "domains": ["engineering"],
                "platform_scopes": ["tasks:read"],
                "mcp_servers": ["github"],
                "script_tools": ["lint"],
                "abilities": ["review-code"],
                "prompt_locked": true,
                "source_type": "native",
                "read_only": false,
                "metadata": {},
                // Older platform versions returned this empty database placeholder
                // alongside the authoritative encrypted prompt.
                "prompt_config": {
                    "system_prompt": "",
                    "developer_prompt": "",
                    "memory_profile": {}
                },
                "encrypted_payload": {
                    "account_id": org_id,
                    "encryption_scope": "org",
                    "object_id": agent_id,
                    "object_type": "manifest.agent.prompt",
                    "algorithm": "AES-256-GCM",
                    "key_version": 1,
                    "nonce": "nonce",
                    "ciphertext": "encrypted-test-payload"
                },
                "created_by": null,
                "created_at": "2026-05-23T00:00:00Z",
                "updated_at": "2026-05-23T00:01:00Z"
            }),
        )
        .await
        .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend = PlatformManifestBackend::new(store, client, TestSensitivePayloadEncoder)
            .with_cached_org_id(Some(org_id));

        let configured = backend
            .configure_agent(AgentConfigureParams {
                data: serde_json::from_value(json!({
                    "slug": "reviewer",
                    "model": "ornith-qwen"
                }))
                .unwrap(),
            })
            .await
            .unwrap();

        assert_eq!(configured.agent.summary.name, "Reviewer");
        assert_eq!(
            configured.agent.summary.description.as_deref(),
            Some("Reviews implementation quality")
        );
        assert_eq!(
            configured.agent.summary.model,
            Some(Slug::derive("ornith-qwen"))
        );
        assert_eq!(configured.agent.domains, vec![Slug::derive("engineering")]);
        assert_eq!(configured.agent.platform_scopes, vec!["tasks:read"]);
        assert_eq!(configured.agent.mcp_servers, vec![Slug::derive("github")]);
        assert_eq!(configured.agent.script_tools, vec![Slug::derive("lint")]);
        assert_eq!(
            configured.agent.abilities,
            vec![Slug::derive("review-code")]
        );
        assert!(configured.agent.prompt_locked);
        assert_eq!(
            configured.agent.prompt_config.system_prompt,
            "DECODED_AGENT_SYSTEM_PROMPT_123"
        );
        assert_eq!(
            configured.agent.prompt_config.developer_prompt,
            "DECODED_AGENT_DEVELOPER_PROMPT_456"
        );
        let requests = server.await.unwrap().unwrap();
        let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["slug"], "reviewer");
        assert_eq!(body["model"], "ornith-qwen");
    }

    #[tokio::test]
    async fn configure_ability_sends_only_encrypted_prompt_payload() {
        let temp = tempdir().unwrap();
        let store = Arc::new(LocalManifestStore::new(temp.path().join("manifests")));
        let org_id = Uuid::new_v4();
        let ability_id = Uuid::new_v4();
        let (base_url, server) = spawn_single_request_server(
            "POST",
            "/api/v1/abilities/configure",
            "201 Created",
            json!({
                "id": ability_id,
                "org_id": org_id,
                "slug": "review-code",
                "name": "review_code",
                "path": "",
                "description": null,
                "activation_condition": "",
                "platform_scopes": [],
                "mcp_servers": [],
                "script_tools": [],
                "source_type": "native",
                "read_only": false,
                "metadata": {},
                "encrypted_payload": {
                    "account_id": org_id,
                    "encryption_scope": "org",
                    "object_id": ability_id,
                    "object_type": "manifest.ability.prompt",
                    "algorithm": "AES-256-GCM",
                    "key_version": 1,
                    "nonce": "nonce",
                    "ciphertext": "encrypted-test-payload"
                },
                "created_by": null,
                "created_at": "2026-05-23T00:00:00Z",
                "updated_at": "2026-05-23T00:00:00Z"
            }),
        )
        .await
        .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend = PlatformManifestBackend::new(store, client, TestSensitivePayloadEncoder)
            .with_cached_org_id(Some(org_id));

        let configured = backend
            .configure_ability(AbilityConfigureParams {
                data: serde_json::from_value(json!({
                    "slug": "review-code",
                    "name": "review_code",
                    "prompt_config": {
                        "developer_prompt": "Sensitive ability prompt"
                    }
                }))
                .unwrap(),
            })
            .await
            .unwrap();

        assert_eq!(
            configured.ability.prompt_config.developer_prompt,
            "Sensitive ability prompt"
        );
        let requests = server.await.unwrap().unwrap();
        let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert!(body.get("prompt_config").is_none());
        assert!(body.get("encrypted_payload").is_some());
        assert!(!requests[0].body.contains("Sensitive ability prompt"));
    }

    #[tokio::test]
    async fn configure_path_scoped_ability_uses_canonical_slug_for_prompt_update() {
        let temp = tempdir().unwrap();
        let manifests_dir = temp.path().join("manifests");
        let store = Arc::new(LocalManifestStore::new(&manifests_dir));
        let org_id = Uuid::new_v4();
        let ability_id = Uuid::new_v4();
        let existing = AbilityManifest {
            slug: Slug::derive("review-code"),
            name: "review_code".to_string(),
            path: Some("testing/e2e".to_string()),
            description: Some("Review code".to_string()),
            activation_condition: "When reviewing code".to_string(),
            prompt_config: nenjo::manifest::AbilityPromptConfig {
                developer_prompt: "Old prompt".to_string(),
            },
            platform_scopes: Vec::new(),
            mcp_servers: Vec::new(),
            script_tools: Vec::new(),
            media: Vec::new(),
            source_type: "native".to_string(),
            read_only: false,
            metadata: json!({}),
        };
        let canonical_slug = existing.manifest_slug().clone();
        store
            .upsert_resource(&ManifestResource::Ability(existing))
            .await
            .unwrap();
        let resource_ids = Arc::new(PlatformResourceIdStore::new(&manifests_dir));
        resource_ids
            .upsert(PlatformResourceKind::Ability, &canonical_slug, ability_id)
            .unwrap();

        let (base_url, server) = spawn_single_request_server(
            "POST",
            "/api/v1/abilities/configure",
            "200 OK",
            json!({
                "id": ability_id,
                "org_id": org_id,
                "slug": canonical_slug,
                "name": "review_code",
                "path": "testing/e2e",
                "description": "Review code",
                "activation_condition": "When reviewing code",
                "platform_scopes": [],
                "mcp_servers": [],
                "script_tools": [],
                "source_type": "native",
                "read_only": false,
                "metadata": {},
                "created_by": null,
                "created_at": "2026-05-23T00:00:00Z",
                "updated_at": "2026-05-23T00:00:00Z"
            }),
        )
        .await
        .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend = PlatformManifestBackend::new(store, client, TestSensitivePayloadEncoder)
            .with_cached_org_id(Some(org_id))
            .with_resource_id_store(resource_ids);

        backend
            .configure_ability(AbilityConfigureParams {
                data: serde_json::from_value(json!({
                    "slug": canonical_slug,
                    "prompt_config": {
                        "developer_prompt": "Updated prompt"
                    }
                }))
                .unwrap(),
            })
            .await
            .unwrap();

        let requests = server.await.unwrap().unwrap();
        let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["slug"], canonical_slug.as_str());
        assert_eq!(body["encrypted_payload"]["object_id"], json!(ability_id));
        assert!(body.get("prompt_config").is_none());
    }

    #[tokio::test]
    async fn configure_context_block_sends_only_encrypted_template_payload() {
        let temp = tempdir().unwrap();
        let store = Arc::new(LocalManifestStore::new(temp.path().join("manifests")));
        let org_id = Uuid::new_v4();
        let block_id = Uuid::new_v4();
        let (base_url, server) = spawn_single_request_server(
            "POST",
            "/api/v1/context-blocks/configure",
            "201 Created",
            json!({
                "id": block_id,
                "org_id": org_id,
                "slug": "repo-guidance",
                "name": "repo_guidance",
                "path": "",
                "description": null,
                "source_type": "native",
                "read_only": false,
                "metadata": {},
                "created_by": null,
                "created_at": "2026-05-23T00:00:00Z",
                "updated_at": "2026-05-23T00:00:00Z"
            }),
        )
        .await
        .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend = PlatformManifestBackend::new(store, client, TestSensitivePayloadEncoder)
            .with_cached_org_id(Some(org_id));

        let configured = backend
            .configure_context_block(ContextBlockConfigureParams {
                data: serde_json::from_value(json!({
                    "slug": "repo-guidance",
                    "name": "repo_guidance",
                    "template": "Sensitive context block template"
                }))
                .unwrap(),
            })
            .await
            .unwrap();

        assert_eq!(
            configured.context_block.template,
            "Sensitive context block template"
        );
        let requests = server.await.unwrap().unwrap();
        let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert!(body.get("template").is_none());
        assert!(body.get("encrypted_payload").is_some());
        assert!(
            !requests[0]
                .body
                .contains("Sensitive context block template")
        );
    }

    #[tokio::test]
    async fn configure_ability_readback_preserves_submitted_prompt() {
        let temp = tempdir().unwrap();
        let store = Arc::new(LocalManifestStore::new(temp.path().join("manifests")));
        let org_id = Uuid::new_v4();
        let ability_id = Uuid::new_v4();
        let (base_url, server) = spawn_single_request_server(
            "POST",
            "/api/v1/abilities/configure",
            "201 Created",
            json!({
                "id": ability_id,
                "org_id": org_id,
                "slug": "mcp-payload-smoke-ability",
                "name": "mcp_payload_smoke_ability",
                "path": "",
                "description": null,
                "activation_condition": "",
                "platform_scopes": [],
                "mcp_servers": [],
                "script_tools": [],
                "source_type": "native",
                "read_only": false,
                "metadata": {},
                "encrypted_payload": {
                    "account_id": org_id,
                    "encryption_scope": "org",
                    "object_id": ability_id,
                    "object_type": "manifest.ability.prompt",
                    "algorithm": "AES-256-GCM",
                    "key_version": 1,
                    "nonce": "nonce",
                    "ciphertext": "encrypted-test-payload"
                },
                "created_by": null,
                "created_at": "2026-05-23T00:00:00Z",
                "updated_at": "2026-05-23T00:00:00Z"
            }),
        )
        .await
        .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend = PlatformManifestBackend::new(store, client, TestSensitivePayloadEncoder)
            .with_cached_org_id(Some(org_id));

        backend
            .configure_ability(AbilityConfigureParams {
                data: serde_json::from_value(json!({
                    "slug": "mcp-payload-smoke-ability",
                    "name": "mcp_payload_smoke_ability",
                    "prompt_config": {
                        "developer_prompt": "SMOKE_ABILITY_PROMPT_123"
                    }
                }))
                .unwrap(),
            })
            .await
            .unwrap();
        let _ = server.await.unwrap().unwrap();

        let result = backend
            .get_ability(AbilitiesGetParams {
                ability: Slug::derive("mcp-payload-smoke-ability"),
            })
            .await
            .unwrap();
        assert_eq!(
            result.ability.prompt_config.developer_prompt,
            "SMOKE_ABILITY_PROMPT_123"
        );
    }

    #[tokio::test]
    async fn configure_domain_readback_preserves_submitted_prompt() {
        let temp = tempdir().unwrap();
        let store = Arc::new(LocalManifestStore::new(temp.path().join("manifests")));
        let org_id = Uuid::new_v4();
        let domain_id = Uuid::new_v4();
        let (base_url, server) = spawn_domain_configure_server(org_id, domain_id)
            .await
            .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend = PlatformManifestBackend::new(store, client, TestSensitivePayloadEncoder)
            .with_cached_org_id(Some(org_id));

        let configured = backend
            .configure_domain(DomainConfigureParams {
                data: serde_json::from_value(json!({
                    "slug": "build-domain",
                    "name": "Build Domain",
                    "command": "#build-domain",
                    "prompt_config": {
                        "developer_prompt_addon": "SMOKE_DOMAIN_PROMPT_123"
                    }
                }))
                .unwrap(),
            })
            .await
            .unwrap();

        let result = backend
            .get_domain(DomainsGetParams {
                domain: configured.domain.summary.slug.clone(),
            })
            .await
            .unwrap();
        assert_eq!(
            result
                .domain
                .prompt_config
                .developer_prompt_addon
                .as_deref(),
            Some("SMOKE_DOMAIN_PROMPT_123")
        );
        let _ = server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn configure_context_block_readback_preserves_submitted_template() {
        let temp = tempdir().unwrap();
        let store = Arc::new(LocalManifestStore::new(temp.path().join("manifests")));
        let org_id = Uuid::new_v4();
        let block_id = Uuid::new_v4();
        let (base_url, server) = spawn_single_request_server(
            "POST",
            "/api/v1/context-blocks/configure",
            "201 Created",
            json!({
                "id": block_id,
                "org_id": org_id,
                "slug": "smoke-mcp-payload-smoke-context",
                "name": "mcp_payload_smoke_context",
                "path": "smoke",
                "description": null,
                "source_type": "native",
                "read_only": false,
                "metadata": {},
                "created_by": null,
                "created_at": "2026-05-23T00:00:00Z",
                "updated_at": "2026-05-23T00:00:00Z"
            }),
        )
        .await
        .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend = PlatformManifestBackend::new(store, client, TestSensitivePayloadEncoder)
            .with_cached_org_id(Some(org_id));

        backend
            .configure_context_block(ContextBlockConfigureParams {
                data: serde_json::from_value(json!({
                    "slug": "mcp-payload-smoke-context",
                    "name": "mcp_payload_smoke_context",
                    "path": "smoke",
                    "template": "SMOKE_CONTEXT_TEMPLATE_123"
                }))
                .unwrap(),
            })
            .await
            .unwrap();
        let _ = server.await.unwrap().unwrap();

        let result = backend
            .get_context_block(ContextBlocksGetParams {
                context_block: Slug::derive("smoke-mcp-payload-smoke-context"),
            })
            .await
            .unwrap();
        assert_eq!(result.context_block.template, "SMOKE_CONTEXT_TEMPLATE_123");
    }

    #[tokio::test]
    async fn get_routine_hydrates_the_complete_graph_and_decrypts_step_instructions() {
        let temp = tempdir().unwrap();
        let store = Arc::new(LocalManifestStore::new(temp.path().join("manifests")));
        let org_id = Uuid::new_v4();
        let routine_id = Uuid::new_v4();
        let draft_id = Uuid::new_v4();
        let done_id = Uuid::new_v4();

        store
            .upsert_resource(&ManifestResource::Routine(RoutineManifest {
                name: "Editorial Pipeline".to_string(),
                slug: Slug::derive("editorial-pipeline"),
                description: None,
                entry_steps: vec![Slug::derive("draft")],
                steps: vec![nenjo::manifest::RoutineStepManifest {
                    slug: Slug::derive("draft"),
                    routine: Slug::derive("editorial-pipeline"),
                    name: "Draft".to_string(),
                    step_type: nenjo::manifest::RoutineStepType::Agent,
                    council: None,
                    agent: Some(Slug::derive("writer")),
                    config: json!({}),
                    order_index: 0,
                }],
                edges: Vec::new(),
            }))
            .await
            .unwrap();

        let (base_url, server) = spawn_single_request_server(
            "GET",
            "/api/v1/routines/editorial-pipeline",
            "200 OK",
            json!({
                "id": routine_id,
                "org_id": org_id,
                "project_id": null,
                "slug": "editorial-pipeline",
                "name": "Editorial Pipeline",
                "description": "Draft and publish",
                "is_default": false,
                "step_count": 2,
                "entry_steps": ["draft"],
                "steps": [
                    {
                        "id": draft_id,
                        "routine_id": routine_id,
                        "slug": "draft",
                        "routine": "editorial-pipeline",
                        "name": "Draft",
                        "step_type": "agent",
                        "agent": "writer",
                        "config": { "metadata": { "channel": "web" } },
                        "encrypted_payload": {
                            "account_id": org_id,
                            "encryption_scope": "org",
                            "object_id": draft_id,
                            "object_type": "routine.step.instructions",
                            "algorithm": "AES-256-GCM",
                            "key_version": 1,
                            "nonce": "nonce",
                            "ciphertext": "encrypted-test-payload"
                        },
                        "position_x": 0.0,
                        "position_y": 0.0,
                        "order_index": 0,
                        "created_at": "2026-05-23T00:00:00Z",
                        "updated_at": "2026-05-23T00:00:00Z"
                    },
                    {
                        "id": done_id,
                        "routine_id": routine_id,
                        "slug": "done",
                        "routine": "editorial-pipeline",
                        "name": "Done",
                        "step_type": "terminal",
                        "config": {},
                        "position_x": 100.0,
                        "position_y": 0.0,
                        "order_index": 1,
                        "created_at": "2026-05-23T00:00:00Z",
                        "updated_at": "2026-05-23T00:00:00Z"
                    }
                ],
                "edges": [{
                    "id": Uuid::new_v4(),
                    "routine_id": routine_id,
                    "routine": "editorial-pipeline",
                    "source_step_id": draft_id,
                    "source_step": "draft",
                    "target_step_id": done_id,
                    "target_step": "done",
                    "condition": "always",
                    "created_at": "2026-05-23T00:00:00Z"
                }],
                "created_by": null,
                "created_at": "2026-05-23T00:00:00Z",
                "updated_at": "2026-05-23T00:00:00Z"
            }),
        )
        .await
        .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend =
            PlatformManifestBackend::new(store.clone(), client, TestSensitivePayloadEncoder)
                .with_cached_org_id(Some(org_id));

        let result = backend
            .get_routine(RoutinesGetParams {
                slug: Slug::derive("editorial-pipeline"),
            })
            .await
            .unwrap();

        assert_eq!(result.routine.entry_steps, vec![Slug::derive("draft")]);
        assert_eq!(result.routine.steps.len(), 2);
        assert_eq!(result.routine.edges.len(), 1);
        assert_eq!(
            result.routine.summary.description.as_deref(),
            Some("Draft and publish")
        );
        assert_eq!(
            result.routine.steps[0].config["instructions"],
            "DECODED_ROUTINE_STEP_INSTRUCTIONS_123"
        );
        assert_eq!(result.routine.steps[0].config["metadata"]["channel"], "web");
        assert_eq!(result.routine.edges[0].source_step, Slug::derive("draft"));
        assert_eq!(result.routine.edges[0].target_step, Slug::derive("done"));
        let cached = store
            .get_routine(&Slug::derive("editorial-pipeline"))
            .await
            .unwrap()
            .unwrap();
        assert_eq!(
            cached.steps[0].config["instructions"],
            "DECODED_ROUTINE_STEP_INSTRUCTIONS_123"
        );

        let requests = server.await.unwrap().unwrap();
        assert_eq!(requests.len(), 1);
        assert_eq!(requests[0].method, "GET");
    }

    #[tokio::test]
    async fn configure_routine_with_uncached_explicit_ref_calls_platform() {
        let temp = tempdir().unwrap();
        let store = Arc::new(LocalManifestStore::new(temp.path().join("manifests")));
        let org_id = Uuid::new_v4();
        let routine_id = Uuid::new_v4();
        let (base_url, server) = spawn_request_sequence_server(vec![
            (
                "GET",
                "/api/v1/routines/brand-design-workflow",
                "404 Not Found",
                json!({ "error": "not found" }),
            ),
            (
                "POST",
                "/api/v1/routines/configure",
                "201 Created",
                json!({
                    "id": routine_id,
                    "org_id": org_id,
                    "project_id": null,
                    "slug": "brand-design-workflow",
                    "name": "Brand Design Workflow",
                    "description": "Updated workflow",
                    "is_default": false,
                    "step_count": 0,
                    "entry_steps": ["done"],
                    "steps": [],
                    "edges": [],
                    "created_by": null,
                    "created_at": "2026-05-23T00:00:00Z",
                    "updated_at": "2026-05-23T00:00:00Z"
                }),
            ),
        ])
        .await
        .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend = PlatformManifestBackend::new(store, client, TestSensitivePayloadEncoder)
            .with_cached_org_id(Some(org_id));

        let result = backend
            .configure_routine(RoutineConfigureParams {
                data: RoutineConfigureDocument {
                    slug: Slug::derive("brand-design-workflow"),
                    name: "Brand Design Workflow".to_string(),
                    description: Some("Updated workflow".to_string()),
                    project_id: None,
                    entry_steps: vec![Slug::derive("done")],
                    steps: vec![RoutineStepInput {
                        id: None,
                        slug: Slug::derive("done"),
                        name: "Done".to_string(),
                        step_type: nenjo::manifest::RoutineStepType::Terminal,
                        council: None,
                        agent: None,
                        config: RoutineStepConfigInput::default(),
                        encrypted_payload: None,
                        position_x: None,
                        position_y: None,
                        order_index: 0,
                    }],
                    edges: Vec::new(),
                },
            })
            .await
            .unwrap();

        assert_eq!(
            result.routine.summary.slug,
            Slug::derive("brand-design-workflow")
        );
        let requests = server.await.unwrap().unwrap();
        assert_eq!(requests.len(), 2);
        assert_eq!(requests[0].method, "GET");
        let body: serde_json::Value = serde_json::from_str(&requests[1].body).unwrap();
        assert_eq!(body["slug"], "brand-design-workflow");
        assert_eq!(body["name"], "Brand Design Workflow");
        assert!(body.get("metadata").is_none());
    }

    #[tokio::test]
    async fn configure_agent_with_uncached_explicit_ref_calls_platform() {
        let temp = tempdir().unwrap();
        let store = Arc::new(LocalManifestStore::new(temp.path().join("manifests")));
        let org_id = Uuid::new_v4();
        let agent_id = Uuid::new_v4();
        let (base_url, server) = spawn_single_request_server(
            "POST",
            "/api/v1/agents/configure",
            "200 OK",
            json!({
                "id": agent_id,
                "org_id": org_id,
                "slug": "brand-designer",
                "name": "Brand Designer",
                "description": "Updated agent",
                "color": null,
                "model": null,
                "model_id": null,
                "model_name": null,
                "domains": [],
                "platform_scopes": [],
                "mcp_servers": [],
                "script_tools": [],
                "abilities": [],
                "prompt_locked": false,
                "source_type": "native",
                "read_only": false,
                "metadata": {},
                "created_by": null,
                "created_at": "2026-05-23T00:00:00Z",
                "updated_at": "2026-05-23T00:00:00Z"
            }),
        )
        .await
        .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend = PlatformManifestBackend::new(store, client, TestSensitivePayloadEncoder)
            .with_cached_org_id(Some(org_id));

        backend
            .configure_agent(AgentConfigureParams {
                data: serde_json::from_value(json!({
                    "slug": "brand-designer",
                    "name": "Brand Designer",
                    "description": "Updated agent"
                }))
                .unwrap(),
            })
            .await
            .unwrap();

        let requests = server.await.unwrap().unwrap();
        let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["slug"], "brand-designer");
    }

    #[tokio::test]
    async fn configure_ability_returns_full_decrypted_document_without_cached_copy() {
        let temp = tempdir().unwrap();
        let store = Arc::new(LocalManifestStore::new(temp.path().join("manifests")));
        let org_id = Uuid::new_v4();
        let ability_id = Uuid::new_v4();
        let (base_url, server) = spawn_single_request_server(
            "POST",
            "/api/v1/abilities/configure",
            "200 OK",
            json!({
                "id": ability_id,
                "org_id": org_id,
                "slug": "brand_review",
                "name": "brand_review",
                "path": "",
                "description": "Updated ability",
                "activation_condition": "When reviewing brand work",
                "platform_scopes": ["tasks:read"],
                "mcp_servers": ["github"],
                "script_tools": ["lint"],
                "source_type": "native",
                "read_only": false,
                "metadata": {},
                "prompt_config": {
                    "developer_prompt": ""
                },
                "encrypted_payload": {
                    "account_id": org_id,
                    "encryption_scope": "org",
                    "object_id": ability_id,
                    "object_type": "manifest.ability.prompt",
                    "algorithm": "AES-256-GCM",
                    "key_version": 1,
                    "nonce": "nonce",
                    "ciphertext": "encrypted-test-payload"
                },
                "created_by": null,
                "created_at": "2026-05-23T00:00:00Z",
                "updated_at": "2026-05-23T00:00:00Z"
            }),
        )
        .await
        .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend = PlatformManifestBackend::new(store, client, TestSensitivePayloadEncoder)
            .with_cached_org_id(Some(org_id));

        let result = backend
            .configure_ability(AbilityConfigureParams {
                data: serde_json::from_value(json!({
                    "slug": "brand_review",
                    "name": "brand_review",
                    "description": "Updated ability"
                }))
                .unwrap(),
            })
            .await
            .unwrap();

        assert_eq!(result.ability.summary.name, "brand_review");
        assert_eq!(
            result.ability.summary.description.as_deref(),
            Some("Updated ability")
        );
        assert_eq!(
            result.ability.activation_condition,
            "When reviewing brand work"
        );
        assert_eq!(result.ability.platform_scopes, vec!["tasks:read"]);
        assert_eq!(result.ability.mcp_servers, vec![Slug::derive("github")]);
        assert_eq!(result.ability.script_tools, vec![Slug::derive("lint")]);
        assert_eq!(
            result.ability.prompt_config.developer_prompt,
            "DECODED_ABILITY_PROMPT_123"
        );

        let requests = server.await.unwrap().unwrap();
        let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["slug"], "brand_review");
    }

    #[tokio::test]
    async fn get_ability_returns_full_decrypted_document_without_cached_copy() {
        let temp = tempdir().unwrap();
        let store = Arc::new(LocalManifestStore::new(temp.path().join("manifests")));
        let org_id = Uuid::new_v4();
        let ability_id = Uuid::new_v4();
        let (base_url, server) = spawn_single_request_server(
            "GET",
            "/api/v1/abilities/brand_review",
            "200 OK",
            json!({
                "id": ability_id,
                "org_id": org_id,
                "slug": "brand_review",
                "name": "brand_review",
                "path": "",
                "description": "Reviews brand work",
                "activation_condition": "When reviewing brand work",
                "platform_scopes": ["tasks:read"],
                "mcp_servers": ["github"],
                "script_tools": ["lint"],
                "source_type": "native",
                "read_only": false,
                "metadata": {},
                "encrypted_payload": {
                    "account_id": org_id,
                    "encryption_scope": "org",
                    "object_id": ability_id,
                    "object_type": "manifest.ability.prompt",
                    "algorithm": "AES-256-GCM",
                    "key_version": 1,
                    "nonce": "nonce",
                    "ciphertext": "encrypted-test-payload"
                },
                "created_by": null,
                "created_at": "2026-05-23T00:00:00Z",
                "updated_at": "2026-05-23T00:00:00Z"
            }),
        )
        .await
        .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend = PlatformManifestBackend::new(store, client, TestSensitivePayloadEncoder)
            .with_cached_org_id(Some(org_id));

        let result = backend
            .get_ability(AbilitiesGetParams {
                ability: Slug::derive("brand_review"),
            })
            .await
            .unwrap();

        assert_eq!(result.ability.summary.name, "brand_review");
        assert_eq!(
            result.ability.prompt_config.developer_prompt,
            "DECODED_ABILITY_PROMPT_123"
        );
        assert_eq!(result.ability.mcp_servers, vec![Slug::derive("github")]);
        assert_eq!(result.ability.script_tools, vec![Slug::derive("lint")]);

        let requests = server.await.unwrap().unwrap();
        assert_eq!(requests[0].path, "/api/v1/abilities/brand_review");
    }

    #[tokio::test]
    async fn configure_domain_with_uncached_explicit_ref_calls_platform() {
        let temp = tempdir().unwrap();
        let store = Arc::new(LocalManifestStore::new(temp.path().join("manifests")));
        let org_id = Uuid::new_v4();
        let domain_id = Uuid::new_v4();
        let (base_url, server) = spawn_single_request_server(
            "POST",
            "/api/v1/domains/configure",
            "200 OK",
            json!({
                "id": domain_id,
                "org_id": org_id,
                "slug": "brand-domain",
                "name": "Brand Domain",
                "path": "",
                "description": "Updated domain",
                "command": "#brand",
                "platform_scopes": [],
                "abilities": [],
                "mcp_servers": [],
                "script_tools": [],
                "source_type": "native",
                "read_only": false,
                "metadata": {},
                "created_by": null,
                "created_at": "2026-05-23T00:00:00Z",
                "updated_at": "2026-05-23T00:00:00Z"
            }),
        )
        .await
        .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend = PlatformManifestBackend::new(store, client, TestSensitivePayloadEncoder)
            .with_cached_org_id(Some(org_id));

        backend
            .configure_domain(DomainConfigureParams {
                data: serde_json::from_value(json!({
                    "slug": "brand-domain",
                    "name": "Brand Domain",
                    "description": "Updated domain"
                }))
                .unwrap(),
            })
            .await
            .unwrap();

        let requests = server.await.unwrap().unwrap();
        let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["slug"], "brand-domain");
    }

    #[tokio::test]
    async fn configure_context_block_returns_full_decrypted_document_without_cached_copy() {
        let temp = tempdir().unwrap();
        let store = Arc::new(LocalManifestStore::new(temp.path().join("manifests")));
        let org_id = Uuid::new_v4();
        let block_id = Uuid::new_v4();
        let (base_url, server) = spawn_single_request_server(
            "POST",
            "/api/v1/context-blocks/configure",
            "200 OK",
            json!({
                "id": block_id,
                "org_id": org_id,
                "slug": "brand-guidance",
                "name": "Brand Guidance",
                "path": "",
                "description": "Updated context",
                "template": "",
                "source_type": "native",
                "read_only": false,
                "metadata": {},
                "encrypted_payload": {
                    "account_id": org_id,
                    "encryption_scope": "org",
                    "object_id": block_id,
                    "object_type": "manifest.context_block.content",
                    "algorithm": "AES-256-GCM",
                    "key_version": 1,
                    "nonce": "nonce",
                    "ciphertext": "encrypted-test-payload"
                },
                "created_by": null,
                "created_at": "2026-05-23T00:00:00Z",
                "updated_at": "2026-05-23T00:00:00Z"
            }),
        )
        .await
        .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend = PlatformManifestBackend::new(store, client, TestSensitivePayloadEncoder)
            .with_cached_org_id(Some(org_id));

        let result = backend
            .configure_context_block(ContextBlockConfigureParams {
                data: serde_json::from_value(json!({
                    "slug": "brand-guidance",
                    "name": "Brand Guidance",
                    "description": "Updated context"
                }))
                .unwrap(),
            })
            .await
            .unwrap();

        assert_eq!(result.context_block.summary.name, "Brand Guidance");
        assert_eq!(
            result.context_block.summary.description.as_deref(),
            Some("Updated context")
        );
        assert_eq!(
            result.context_block.template,
            "DECODED_CONTEXT_TEMPLATE_123"
        );
        let requests = server.await.unwrap().unwrap();
        let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert_eq!(body["slug"], "brand-guidance");
    }

    async fn spawn_knowledge_create_server(
        pack_id: Uuid,
        doc_id: Uuid,
    ) -> Result<(
        String,
        tokio::task::JoinHandle<Result<Vec<RecordedRequest>>>,
    )> {
        let org_id = Uuid::new_v4();
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let base_url = format!("http://{address}");
        let handle = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..1 {
                let (mut stream, _) = listener.accept().await?;
                let request = read_request(&mut stream).await?;
                let body = match (request.method.as_str(), request.path.as_str()) {
                    ("POST", "/api/v1/knowledge/test-pack/items") => response(
                        "201 Created",
                        json!({
                            "id": doc_id,
                            "org_id": org_id,
                            "pack_id": pack_id,
                            "slug": "ownership-lifetimes-a1b2c3d4",
                            "filename": "ownership-lifetimes.md",
                            "path": "rust/ownership",
                            "title": "Ownership & Lifetimes",
                            "kind": "guide",
                            "summary": "Ownership and lifetime guidance",
                            "tags": ["rust", "ownership"],
                            "content_type": "text/markdown",
                            "created_at": "2026-05-23T00:00:00Z",
                            "updated_at": "2026-05-23T00:00:00Z"
                        }),
                    ),
                    _ => response("404 Not Found", json!({ "error": "not found" })),
                };
                stream.write_all(body.as_bytes()).await?;
                requests.push(request);
            }
            Ok(requests)
        });
        Ok((base_url, handle))
    }

    async fn spawn_domain_configure_server(
        org_id: Uuid,
        domain_id: Uuid,
    ) -> Result<(
        String,
        tokio::task::JoinHandle<Result<Vec<RecordedRequest>>>,
    )> {
        let listener = TcpListener::bind("127.0.0.1:0").await?;
        let address = listener.local_addr()?;
        let base_url = format!("http://{address}");
        let handle = tokio::spawn(async move {
            let mut requests = Vec::new();
            for _ in 0..1 {
                let (mut stream, _) = listener.accept().await?;
                let request = read_request(&mut stream).await?;
                let body = match (request.method.as_str(), request.path.as_str()) {
                    ("POST", "/api/v1/domains/configure") => response(
                        "201 Created",
                        json!({
                            "id": domain_id,
                            "org_id": org_id,
                            "slug": "build-domain",
                            "name": "Build Domain",
                            "path": "",
                            "description": null,
                            "command": "#build-domain",
                            "platform_scopes": [],
                            "abilities": [],
                            "mcp_servers": [],
                            "script_tools": [],
                            "source_type": "native",
                            "read_only": false,
                            "metadata": {},
                            "created_by": null,
                            "created_at": "2026-05-23T00:00:00Z",
                            "updated_at": "2026-05-23T00:00:00Z",
                            "encrypted_payload": {
                                "account_id": org_id,
                                "encryption_scope": "org",
                                "object_id": domain_id,
                                "object_type": "manifest.domain.prompt",
                                "algorithm": "AES-256-GCM",
                                "key_version": 1,
                                "nonce": "nonce",
                                "ciphertext": "encrypted-test-payload",
                            }
                        }),
                    ),
                    _ => response("404 Not Found", json!({ "error": "not found" })),
                };
                stream.write_all(body.as_bytes()).await?;
                requests.push(request);
            }
            Ok(requests)
        });
        Ok((base_url, handle))
    }

    #[tokio::test]
    async fn configure_domain_preserves_submitted_prompt_for_followup_get() {
        let temp = tempdir().unwrap();
        let store = Arc::new(LocalManifestStore::new(temp.path().join("manifests")));
        let org_id = Uuid::new_v4();
        let domain_id = Uuid::new_v4();
        let (base_url, server) = spawn_domain_configure_server(org_id, domain_id)
            .await
            .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend = PlatformManifestBackend::new(store, client, TestSensitivePayloadEncoder)
            .with_cached_org_id(Some(org_id));

        let prompt_config = nenjo::manifest::DomainPromptConfig {
            developer_prompt_addon: Some("Build domain instructions".to_string()),
        };
        let configured = backend
            .configure_domain(DomainConfigureParams {
                data: serde_json::from_value(json!({
                    "slug": "build-domain",
                    "name": "Build Domain",
                    "command": "#build-domain",
                    "prompt_config": prompt_config
                }))
                .unwrap(),
            })
            .await
            .unwrap();

        assert_eq!(
            configured.domain.prompt_config.developer_prompt_addon,
            prompt_config.developer_prompt_addon
        );

        let fetched = backend
            .get_domain(DomainsGetParams {
                domain: configured.domain.summary.slug.clone(),
            })
            .await
            .unwrap();
        assert_eq!(
            fetched.domain.prompt_config.developer_prompt_addon,
            prompt_config.developer_prompt_addon
        );

        let requests = server.await.unwrap().unwrap();
        let body: serde_json::Value = serde_json::from_str(&requests[0].body).unwrap();
        assert!(body.get("prompt_config").is_none());
        assert!(body.get("encrypted_payload").is_some());
    }

    #[tokio::test]
    async fn get_domain_decodes_remote_encrypted_prompt_into_local_cache() {
        let temp = tempdir().unwrap();
        let store = Arc::new(LocalManifestStore::new(temp.path().join("manifests")));
        let org_id = Uuid::new_v4();
        let domain_id = Uuid::new_v4();
        let (base_url, server) = spawn_single_request_server(
            "GET",
            "/api/v1/domains/build-domain",
            "200 OK",
            json!({
                "id": domain_id,
                "org_id": org_id,
                "slug": "build-domain",
                "name": "Build Domain",
                "path": "",
                "description": null,
                "command": "#build-domain",
                "platform_scopes": [],
                "abilities": [],
                "mcp_servers": [],
                "script_tools": [],
                "source_type": "native",
                "read_only": false,
                "metadata": {},
                "created_by": null,
                "created_at": "2026-05-23T00:00:00Z",
                "updated_at": "2026-05-23T00:00:00Z",
                "prompt_config": null,
                "encrypted_payload": {
                    "account_id": org_id,
                    "encryption_scope": "org",
                    "object_id": domain_id,
                    "object_type": "manifest.domain.prompt",
                    "algorithm": "AES-256-GCM",
                    "key_version": 1,
                    "nonce": "nonce",
                    "ciphertext": "encrypted-test-payload"
                }
            }),
        )
        .await
        .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend = PlatformManifestBackend::new(store, client, TestSensitivePayloadEncoder)
            .with_cached_org_id(Some(org_id));

        let fetched = backend
            .get_domain(DomainsGetParams {
                domain: Slug::derive("build-domain"),
            })
            .await
            .unwrap();
        assert_eq!(
            fetched
                .domain
                .prompt_config
                .developer_prompt_addon
                .as_deref(),
            Some("DECODED_DOMAIN_PROMPT_123")
        );

        let cached = backend
            .local_store
            .list_domains()
            .await
            .unwrap()
            .into_iter()
            .any(|domain| {
                domain.prompt_config.developer_prompt_addon.as_deref()
                    == Some("DECODED_DOMAIN_PROMPT_123")
            });
        assert!(cached);
        let _ = server.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn create_knowledge_doc_without_doc_returns_generated_slug() {
        let temp = tempdir().unwrap();
        let store = Arc::new(LocalManifestStore::new(temp.path().join("manifests")));
        let pack_id = Uuid::new_v4();
        let doc_id = Uuid::new_v4();
        let (base_url, server) = spawn_knowledge_create_server(pack_id, doc_id)
            .await
            .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend = PlatformManifestBackend::new(store, client, TestSensitivePayloadEncoder)
            .with_cached_org_id(Some(Uuid::new_v4()));

        let result = backend
            .create_knowledge_doc(KnowledgeDocCreateParams {
                data: KnowledgeDocCreateDocument {
                    pack: Slug::parse("test-pack").unwrap(),
                    filename: "ownership-lifetimes.md".into(),
                    content: "# Ownership & Lifetimes".into(),
                    content_type: Some("text/markdown".into()),
                    path: Some("rust/ownership".into()),
                    title: Some("Ownership & Lifetimes".into()),
                    kind: Some("guide".into()),
                    summary: Some("Ownership and lifetime guidance".into()),
                    tags: vec!["rust".into(), "ownership".into()],
                    related: Vec::new(),
                },
            })
            .await
            .unwrap();

        assert_eq!(result.knowledge_doc.pack.as_str(), "test-pack");
        assert_eq!(
            result.knowledge_doc.slug.as_str(),
            "ownership-lifetimes-a1b2c3d4"
        );
        assert_eq!(
            result.knowledge_doc.title.as_deref(),
            Some("Ownership & Lifetimes")
        );

        let requests = server.await.unwrap().unwrap();
        assert_eq!(
            requests
                .iter()
                .map(|request| (request.method.as_str(), request.path.clone()))
                .collect::<Vec<_>>(),
            vec![("POST", "/api/v1/knowledge/test-pack/items".to_string())]
        );
        assert!(!requests[0].body.contains("name=\"slug\""));
        assert!(requests[0].body.contains("name=\"file\""));
        assert!(
            requests[0]
                .body
                .contains("filename=\"ownership-lifetimes.md\"")
        );
        assert!(!requests[0].body.contains("# Ownership & Lifetimes"));
        assert!(requests[0].body.contains("encrypted-test-payload"));
    }

    #[tokio::test]
    async fn update_knowledge_doc_with_content_metadata_and_related_calls_all_slug_paths() {
        let temp = tempdir().unwrap();
        let store = Arc::new(LocalManifestStore::new(temp.path().join("manifests")));
        let pack_id = Uuid::new_v4();
        let doc_id = Uuid::new_v4();
        let target_doc_id = Uuid::new_v4();
        let (base_url, server) = spawn_knowledge_update_server(pack_id, doc_id, target_doc_id)
            .await
            .unwrap();
        let client = PlatformManifestClient::new(base_url, "test").unwrap();
        let backend = PlatformManifestBackend::new(store, client, TestSensitivePayloadEncoder)
            .with_cached_org_id(Some(Uuid::new_v4()));

        let result = backend
            .update_knowledge_doc(KnowledgeDocUpdateParams {
                pack: Slug::parse("test-pack").unwrap(),
                slug: Slug::parse("guide").unwrap(),
                data: KnowledgeDocUpdateDocument {
                    filename: Some("guide.md".into()),
                    content: Some("updated content".into()),
                    path: Some(Some("docs/guide.md".into())),
                    title: Some(Some("Guide".into())),
                    kind: Some(Some("guide".into())),
                    summary: Some(Some("Updated guide".into())),
                    tags: Some(vec!["core".into()]),
                    related: Some(vec![KnowledgeDocRelatedDocument {
                        target_doc: "target".to_string(),
                        edge_type: "references".into(),
                        note: Some("see target".into()),
                    }]),
                },
            })
            .await
            .unwrap();

        assert_eq!(result.knowledge_doc.pack.as_str(), "test-pack");
        assert_eq!(result.knowledge_doc.slug.as_str(), "guide");
        assert_eq!(result.knowledge_doc.path.as_deref(), Some("docs/guide.md"));
        assert_eq!(result.knowledge_doc.title.as_deref(), Some("Guide"));
        assert_eq!(result.knowledge_doc.tags, vec!["core"]);
        assert_eq!(result.edges.len(), 1);
        assert_eq!(result.edges[0].target_doc, "target");

        let requests = server.await.unwrap().unwrap();
        let expected_paths = [
            "/api/v1/knowledge/test-pack/items".to_string(),
            "/api/v1/knowledge/test-pack/items/guide/content".to_string(),
            "/api/v1/knowledge/test-pack/items/guide".to_string(),
            "/api/v1/knowledge/test-pack/items/guide/edges".to_string(),
        ];
        assert_eq!(
            requests
                .iter()
                .map(|request| (request.method.as_str(), request.path.clone()))
                .collect::<Vec<_>>(),
            vec![
                ("GET", expected_paths[0].clone()),
                ("PUT", expected_paths[1].clone()),
                ("PATCH", expected_paths[2].clone()),
                ("PUT", expected_paths[3].clone()),
            ]
        );
        assert!(!requests[1].body.contains("updated content"));
        assert!(requests[1].body.contains("encrypted-test-payload"));
        assert!(requests[2].body.contains("\"filename\":\"guide.md\""));
        assert!(!requests[2].body.contains("updated content"));
        assert!(!requests[2].body.contains("related"));
        assert!(requests[3].body.contains("target"));
        assert!(requests[3].body.contains("references"));
    }

    #[tokio::test]
    async fn local_manifest_org_id_uses_cached_bootstrap_org_id() {
        let (backend, _project_id, _pack_slug, _temp) = library_backend_fixture().await.unwrap();
        let org_id = Uuid::new_v4();
        let backend = backend.with_cached_org_id(Some(org_id));

        assert_eq!(backend.local_manifest_org_id().await.unwrap(), org_id);
    }
}
