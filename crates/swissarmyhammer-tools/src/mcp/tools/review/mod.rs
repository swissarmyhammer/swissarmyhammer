//! Operation-based `review` MCP tool.
//!
//! A single op-dispatched tool — like `git`, `kanban`, and `code_context` — that
//! exposes the local multi-agent review engine plus validator introspection. The
//! tool is a thin dispatch shim: it maps `op` → action, resolves the engine's
//! inputs from the MCP session/work-dir, calls the engine, and serializes the
//! result. No pipeline logic lives here (it lives in
//! [`swissarmyhammer_validators::review`]).
//!
//! ## Ops
//!
//! | Op | Purpose |
//! |----|---------|
//! | `review file` | Review a file path or glob (the scope's noun). |
//! | `review working` | Review uncommitted changes vs HEAD. |
//! | `review sha` | Review the changes in/since a commit or range. |
//! | `list validators` | Summarize the loaded RuleSet stack. |
//! | `dump validators` | Write every rule the given paths match to one markdown file. |
//! | `get validator` | One validator's frontmatter, probes, and rule bodies. |
//! | `check validators` | Lint every loaded validator. |
//!
//! The three `review` ops drive the engine over a live ACP agent, supplied to the
//! tool through an [`AgentFactory`](review_op::AgentFactory) seam (the production
//! server injects the configured backend; tests inject a scripted agent). The
//! loader-read ops need no agent.

/// The three pipeline ops (`review file/working/sha`): scope resolution, engine
/// invocation over a live ACP agent, and progress/content notification streaming.
pub mod review_op;
/// The validator introspection ops (`list/dump/get/check validators`): loader
/// reads over the builtin → user → project RuleSet stack, no agent required.
pub mod validators;

use async_trait::async_trait;
use once_cell::sync::Lazy;
use rmcp::model::CallToolResult;
use swissarmyhammer_common::utils::find_git_repository_root_from;
use swissarmyhammer_operations::{
    generate_mcp_schema_full, generate_mcp_schema_wire, Operation, ParamMeta, ParamType,
    SchemaConfig,
};
use swissarmyhammer_validators::review::{locate_review, Scope};

use crate::mcp::op_tool_helpers::{
    bool_arg, is_glob_pattern, json_result, string_arg, string_array_arg, usize_arg,
};
use crate::mcp::tool_registry::{McpTool, ToolContext, ToolRegistry};
use review_op::{AgentFactory, EmbedderFactory, ReviewRequest, ReviewResponse};

// ---------------------------------------------------------------------------
// Operations (verb + noun + parameter metadata) — schema + CLI generation.
// ---------------------------------------------------------------------------

/// The shared `validators?[]` modifier, declared once and spliced into each
/// `review` op's parameter list (ParamMeta is not `Copy`, so it is re-stated
/// rather than indexed out of a shared static).
const VALIDATORS_PARAM: ParamMeta = ParamMeta::new("validators")
    .description(
        "Optional subset of validator names to run (defaults to every matching validator).",
    )
    .param_type(ParamType::Array);

/// The shared `backend?` modifier.
const BACKEND_PARAM: ParamMeta = ParamMeta::new("backend")
    .description("Agent backend / concurrency policy: `session` (remote default) or `local` (one in-process worker).")
    .param_type(ParamType::String);

/// The shared `batch_size?` modifier (bytes), declared once and spliced into each
/// `review` op's parameter list.
const BATCH_SIZE_PARAM: ParamMeta = ParamMeta::new("batch_size")
    .description(
        "Max RENDERED file content per review batch, in BYTES. Defaults to the agent's prompt cap, and a larger value is clamped down to it — the batch budget and the cap the agent rejects a prompt against are one number. Changed files are packed whole into batches up to this budget and each batch is reviewed independently. It is also the ceiling on the per-file cap: a file whose rendered block alone exceeds the stricter of this value and half the agent's prompt cap is skipped and reported as \"not reviewed, too large\" in the report — it never blocks review of the rest. That cap is a constant, so the same file gets the same verdict however many files the change carries. Lower it for smaller batches. Must be a non-negative integer; a negative or fractional value is ignored (falls back to the default).",
    )
    .param_type(ParamType::Integer);

/// The shared `root?` modifier: the git worktree the review runs in, declared
/// once and spliced into each `review` op's parameter list.
const ROOT_PARAM: ParamMeta = ParamMeta::new("root")
    .description(
        "A folder inside the git worktree to review: absolute, or relative to the session's repository root. The review resolves its whole scope against that worktree's top level and `HEAD` — changed files, sha ranges, file contents, tool rules, project validators and ignore files. It must be in the session's repository or in one of its git worktrees (`git worktree add`, inside or beside the repository); any other folder is refused. Defaults to the working tree the session started in.",
    )
    .param_type(ParamType::String);

/// `review file` — review an explicit file path or glob.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReviewFile;

static REVIEW_FILE_PARAMS: &[ParamMeta] = &[
    ParamMeta::new("path")
        .description("A file path or glob to review (reviewed whole when there is no diff). A relative path is relative to the top level of the session's working tree, or of the `root` worktree when `root` is given. An absolute path is accepted when it is in the session's repository or in one of its git worktrees; the review then runs in the worktree that contains it.")
        .param_type(ParamType::String)
        .required(),
    ROOT_PARAM,
    VALIDATORS_PARAM,
    BACKEND_PARAM,
    BATCH_SIZE_PARAM,
];

impl Operation for ReviewFile {
    fn verb(&self) -> &'static str {
        "review"
    }
    fn noun(&self) -> &'static str {
        "file"
    }
    fn description(&self) -> &'static str {
        "Review an explicit file path or glob with the multi-agent review engine"
    }
    fn parameters(&self) -> &'static [ParamMeta] {
        REVIEW_FILE_PARAMS
    }
}

/// `review working` — review uncommitted changes vs HEAD.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReviewWorking;

impl Operation for ReviewWorking {
    fn verb(&self) -> &'static str {
        "review"
    }
    fn noun(&self) -> &'static str {
        "working"
    }
    fn description(&self) -> &'static str {
        "Review uncommitted changes vs HEAD with the multi-agent review engine"
    }
    fn parameters(&self) -> &'static [ParamMeta] {
        REVIEW_WORKING_PARAMS
    }
}

static REVIEW_WORKING_PARAMS: &[ParamMeta] = &[
    ROOT_PARAM,
    VALIDATORS_PARAM,
    BACKEND_PARAM,
    BATCH_SIZE_PARAM,
];

/// `review sha` — review the changes in/since a commit or range.
#[derive(Clone, Copy, Debug, Default)]
pub struct ReviewSha;

static REVIEW_SHA_PARAMS: &[ParamMeta] = &[
    ParamMeta::new("sha")
        .description("A commit sha or range (e.g. `HEAD~1..HEAD`) whose changes to review. `HEAD` is the `HEAD` of the session's working tree, or of the `root` worktree when `root` is given.")
        .param_type(ParamType::String)
        .required(),
    ROOT_PARAM,
    VALIDATORS_PARAM,
    BACKEND_PARAM,
    BATCH_SIZE_PARAM,
];

impl Operation for ReviewSha {
    fn verb(&self) -> &'static str {
        "review"
    }
    fn noun(&self) -> &'static str {
        "sha"
    }
    fn description(&self) -> &'static str {
        "Review the changes in/since a commit or range with the multi-agent review engine"
    }
    fn parameters(&self) -> &'static [ParamMeta] {
        REVIEW_SHA_PARAMS
    }
}

/// `list validators` — summarize the loaded RuleSet stack.
#[derive(Clone, Copy, Debug, Default)]
pub struct ListValidators;

static LIST_VALIDATORS_PARAMS: &[ParamMeta] = &[
    ParamMeta::new("source")
        .description("Filter by precedence layer: `builtin` | `user` | `project` | `all`.")
        .param_type(ParamType::String),
    ParamMeta::new("match")
        .description("Filter to validators whose globs match this path/glob.")
        .param_type(ParamType::String),
    ParamMeta::new("rules")
        .description(
            "Also return each validator's rules — name plus verbatim body (default false). With `match: <file>` this returns, in one call, the full rule text a review will enforce on that file.",
        )
        .param_type(ParamType::Boolean),
];

impl Operation for ListValidators {
    fn verb(&self) -> &'static str {
        "list"
    }
    fn noun(&self) -> &'static str {
        "validators"
    }
    fn description(&self) -> &'static str {
        "List the loaded validators (RuleSets), their source layer, globs, and probes"
    }
    fn parameters(&self) -> &'static [ParamMeta] {
        LIST_VALIDATORS_PARAMS
    }
}

/// `dump validators` — write every rule the given paths match to one file.
#[derive(Clone, Copy, Debug, Default)]
pub struct DumpValidators;

static DUMP_VALIDATORS_PARAMS: &[ParamMeta] = &[ParamMeta::new("paths")
    .description(
        "One example file path per distinct extension you will edit. Accepts a single string, an array of strings, or a stringified JSON array.",
    )
    .param_type(ParamType::Array)
    .required()];

impl Operation for DumpValidators {
    fn verb(&self) -> &'static str {
        "dump"
    }
    fn noun(&self) -> &'static str {
        "validators"
    }
    fn description(&self) -> &'static str {
        "Write every rule the given paths match to one markdown file and return its path"
    }
    fn parameters(&self) -> &'static [ParamMeta] {
        DUMP_VALIDATORS_PARAMS
    }
}

/// `get validator` — one validator's full detail.
#[derive(Clone, Copy, Debug, Default)]
pub struct GetValidator;

static GET_VALIDATOR_PARAMS: &[ParamMeta] = &[ParamMeta::new("name")
    .description("The validator (RuleSet) name to read.")
    .param_type(ParamType::String)
    .required()];

impl Operation for GetValidator {
    fn verb(&self) -> &'static str {
        "get"
    }
    fn noun(&self) -> &'static str {
        "validator"
    }
    fn description(&self) -> &'static str {
        "Read one validator's frontmatter, probes, and full rule bodies"
    }
    fn parameters(&self) -> &'static [ParamMeta] {
        GET_VALIDATOR_PARAMS
    }
}

/// `check validators` — lint every loaded validator.
#[derive(Clone, Copy, Debug, Default)]
pub struct CheckValidators;

impl Operation for CheckValidators {
    fn verb(&self) -> &'static str {
        "check"
    }
    fn noun(&self) -> &'static str {
        "validators"
    }
    fn description(&self) -> &'static str {
        "Lint every loaded validator: globs compile, no stray trigger, probes exist"
    }
    fn parameters(&self) -> &'static [ParamMeta] {
        &[]
    }
}

static REVIEW_FILE: Lazy<ReviewFile> = Lazy::new(ReviewFile::default);
static REVIEW_WORKING: Lazy<ReviewWorking> = Lazy::new(ReviewWorking::default);
static REVIEW_SHA: Lazy<ReviewSha> = Lazy::new(ReviewSha::default);
static LIST_VALIDATORS: Lazy<ListValidators> = Lazy::new(ListValidators::default);
static DUMP_VALIDATORS: Lazy<DumpValidators> = Lazy::new(DumpValidators::default);
static GET_VALIDATOR: Lazy<GetValidator> = Lazy::new(GetValidator::default);
static CHECK_VALIDATORS: Lazy<CheckValidators> = Lazy::new(CheckValidators::default);

/// The full operation set the `review` tool advertises.
pub static REVIEW_OPERATIONS: Lazy<Vec<&'static dyn Operation>> = Lazy::new(|| {
    vec![
        &*REVIEW_FILE as &dyn Operation,
        &*REVIEW_WORKING as &dyn Operation,
        &*REVIEW_SHA as &dyn Operation,
        &*LIST_VALIDATORS as &dyn Operation,
        &*DUMP_VALIDATORS as &dyn Operation,
        &*GET_VALIDATOR as &dyn Operation,
        &*CHECK_VALIDATORS as &dyn Operation,
    ]
});

/// The op dispatched when a call omits `op` (or sends it empty).
///
/// Named so the default in [`ReviewTool::execute`] and its match arm share one
/// definition and can never diverge; a test pins it to the `review working`
/// operation advertised by [`REVIEW_OPERATIONS`].
const DEFAULT_OP: &str = "review working";

// ---------------------------------------------------------------------------
// The tool.
// ---------------------------------------------------------------------------

/// The operation-based `review` MCP tool.
///
/// Holds an optional [`AgentFactory`]: the loader-read ops (`list`/`dump`/`get`/
/// `check` validators) never use it, but the three `review` ops require it. The
/// production server injects a factory that builds the configured backend; a
/// tool constructed without one (the default) serves the loader-read ops and
/// returns an actionable error for the `review` ops.
#[derive(Default)]
pub struct ReviewTool {
    /// The live-agent factory the `review` ops drive, if wired.
    agent_factory: Option<AgentFactory>,
    /// The embedder factory the probe runner uses; defaults to the loaded
    /// platform embedder when unset.
    embedder_factory: Option<EmbedderFactory>,
    /// The pinned pool worker count from `review.concurrency`, applied by the
    /// server at the wiring layer. `None` defers to the coarse `backend` policy.
    concurrency: Option<usize>,
    /// The workspace the `sah doctor` surface reports on, set at the wiring
    /// layer by [`register_review_tool_for_workspace`].
    ///
    /// The MCP ops never read it — they take the root from the session
    /// ([`ReviewTool::session_workspace_root`]) — but [`Doctorable`] carries no
    /// session, so the doctor's workspace has to be tool state.
    ///
    /// [`Doctorable`]: swissarmyhammer_common::health::Doctorable
    doctor_workspace_root: Option<std::path::PathBuf>,
}

impl std::fmt::Debug for ReviewTool {
    /// Manual impl: the two factory fields are trait objects (closures) with no
    /// `Debug` of their own, so they render by presence/absence instead.
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ReviewTool")
            .field(
                "agent_factory",
                &self.agent_factory.as_ref().map(|_| "AgentFactory"),
            )
            .field(
                "embedder_factory",
                &self.embedder_factory.as_ref().map(|_| "EmbedderFactory"),
            )
            .field("concurrency", &self.concurrency)
            .field("doctor_workspace_root", &self.doctor_workspace_root)
            .finish()
    }
}

impl ReviewTool {
    /// A tool with no agent factory — loader-read ops only.
    pub fn new() -> Self {
        Self {
            agent_factory: None,
            embedder_factory: None,
            concurrency: None,
            doctor_workspace_root: None,
        }
    }

    /// Attach the live-agent factory the three `review` ops drive.
    pub fn with_agent_factory(mut self, factory: AgentFactory) -> Self {
        self.agent_factory = Some(factory);
        self
    }

    /// Override the embedder factory (defaults to the loaded platform embedder).
    pub fn with_embedder_factory(mut self, factory: EmbedderFactory) -> Self {
        self.embedder_factory = Some(factory);
        self
    }

    /// Pin the review pool worker count from the `review.concurrency` config.
    ///
    /// `Some(n)` pins every `review` op's pool to `n` workers regardless of the
    /// coarse `backend` choice; `None` (the default) defers to the backend
    /// policy. The server sets this when it wires the configured tool.
    pub fn with_concurrency(mut self, concurrency: Option<usize>) -> Self {
        self.concurrency = concurrency;
        self
    }

    /// Pin the workspace the `sah doctor` surface reports on.
    ///
    /// `sah doctor` runs against one workspace and has no MCP session to name
    /// it, so the wiring layer resolves the root and pins it here. `None` (the
    /// default) lints the builtin and user layers alone.
    pub fn with_doctor_workspace_root(mut self, root: Option<std::path::PathBuf>) -> Self {
        self.doctor_workspace_root = root;
        self
    }

    /// The workspace root the MCP session work-dir names (never
    /// `current_dir()`): the explicit `working_dir`, then its git root.
    ///
    /// `None` when the session carries no working directory. The loader-read
    /// ops take it as-is and fail closed — no root resolves no project layer
    /// and no project types, so a `project_types`-keyed validator does not
    /// match.
    fn session_workspace_root(&self, context: &ToolContext) -> Option<std::path::PathBuf> {
        let working_dir = context.working_dir.clone()?;
        Some(find_git_repository_root_from(&working_dir).unwrap_or(working_dir))
    }

    /// Resolve the repository root the three `review` ops need.
    ///
    /// The same [`Self::session_workspace_root`] resolution, but a missing
    /// session working directory is an error: the engine cannot diff a
    /// workspace it cannot locate.
    fn resolve_repo_path(
        &self,
        context: &ToolContext,
    ) -> Result<std::path::PathBuf, rmcp::ErrorData> {
        self.session_workspace_root(context).ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "review tool requires a session working directory (working_dir is unset)",
                None,
            )
        })
    }

    /// Dispatch one of the three `review` ops: build the scope, resolve inputs,
    /// drive the engine, and serialize the report.
    async fn execute_review(
        &self,
        scope: Scope,
        args: &serde_json::Map<String, serde_json::Value>,
        context: &ToolContext,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        let factory = self.agent_factory.as_ref().ok_or_else(|| {
            rmcp::ErrorData::internal_error(
                "the `review` ops need a live agent; this tool was built without an agent factory. \
                 The `sah tool review ...` CLI route never wires one, so it cannot run these ops — \
                 call `review file`/`review working`/`review sha` through the MCP `review` tool from \
                 a connected agent (e.g. `sah serve`) instead. (The loader-read ops \
                 `list`/`dump`/`get`/`check validators` work from either route, no agent required.)",
                None,
            )
        })?;

        // The session root is the tree the server started in. The call can
        // name another working tree of the same repository — by `root`, or by
        // a `path` inside it — and the whole review then runs in that tree.
        let session_root = self.resolve_repo_path(context)?;
        let (repo_path, scope) =
            locate_review(&session_root, string_arg(args, "root").as_deref(), scope)
                .map_err(|e| rmcp::ErrorData::invalid_params(e.to_string(), None))?
                .into_parts();
        let request = ReviewRequest::new(scope)
            .with_session_root(Some(session_root))
            .with_backend(string_arg(args, "backend"))
            .with_validators(string_array_arg(args, "validators"))
            .with_concurrency(self.concurrency)
            .with_batch_size(usize_arg(args, "batch_size"));

        let embedder_factory = self
            .embedder_factory
            .clone()
            .unwrap_or_else(review_op::default_embedder_factory);
        let now = chrono::Local::now().format("%Y-%m-%d %H:%M").to_string();

        // Streaming bridge (one per call, whenever any transport can carry
        // something — MCP peer, in-process sink): spawned HERE on the outer
        // runtime, BEFORE `run_review_request` enters its spawn_blocking +
        // nested current-thread runtime — only the sync UnboundedSender
        // crosses in. A peer WITHOUT a progressToken still gets a bridge
        // (content-only: notifications/message + keep-alive; progress ticks
        // are token-gated per the MCP spec). Only no-transport-at-all → None
        // → zero notifications.
        let (progress, drain) = match review_op::spawn_review_progress_bridge(context) {
            Some(bridge) => {
                let (sender, drain) = bridge.into_parts();
                (Some(sender), Some(drain))
            }
            None => (None, None),
        };

        let result = review_op::run_review_request(
            request,
            &repo_path,
            embedder_factory,
            factory.clone(),
            &now,
            progress,
        )
        .await;

        // The pipeline dropped its sender when it finished, so the bridge
        // drains to completion; await it so every buffered notification is
        // flushed to the client before the final result returns. Progress is
        // advisory — a drain that did not join cleanly is logged, never fatal.
        if let Some(drain) = drain {
            if let Err(err) = drain.await {
                tracing::warn!(error = ?err, "review: progress drain task did not join cleanly");
            }
        }

        let report = result.map_err(|e| rmcp::ErrorData::internal_error(e.to_string(), None))?;
        json_result(&ReviewResponse::from(report))
    }
}

/// The `sah doctor` category the review tool's validator checks report under.
const VALIDATORS_CATEGORY: &str = "validators";

impl swissarmyhammer_common::health::Doctorable for ReviewTool {
    fn name(&self) -> &str {
        <Self as McpTool>::name(self)
    }

    fn category(&self) -> &str {
        VALIDATORS_CATEGORY
    }

    /// Lint every loaded validator and surface the result in `sah doctor`.
    ///
    /// Reuses the engine's `check validators` lint (the same loader read + lint
    /// the `check validators` op runs — no agent, no review run, no re-linting
    /// here). All valid → one OK line; each problem → one Error line naming the
    /// offending validator, describing the problem, and carrying a fix.
    ///
    /// Workspace resolution: the project layer comes from the root the wiring
    /// layer pinned with [`ReviewTool::with_doctor_workspace_root`] — the
    /// workspace `sah doctor` was asked about — never a `current_dir()` read
    /// taken here.
    fn run_health_checks(&self) -> Vec<swissarmyhammer_common::health::HealthCheck> {
        use swissarmyhammer_common::health::HealthCheck;

        match validators::check_validators(self.doctor_workspace_root.as_deref()) {
            Ok(response) if response.ok => {
                vec![HealthCheck::ok(
                    "Validators",
                    format!("{} validators loaded, all valid", response.count),
                    VALIDATORS_CATEGORY,
                )]
            }
            Ok(response) => response
                .errors
                .into_iter()
                .map(|problem| {
                    HealthCheck::error(
                        format!("Validator {}", problem.path),
                        problem.problem,
                        Some(
                            "Fix the validator's VALIDATOR.md frontmatter (see `review check \
                             validators` for the full lint)"
                                .to_string(),
                        ),
                        VALIDATORS_CATEGORY,
                    )
                })
                .collect(),
            Err(e) => vec![HealthCheck::error(
                "Validators",
                format!("failed to lint validators: {e}"),
                Some("Ensure the validator directories are readable".to_string()),
                VALIDATORS_CATEGORY,
            )],
        }
    }
}

crate::impl_empty_initializable!(ReviewTool);

/// Shared schema config for the review tool, so the wire and full generators
/// stay in lockstep on the description.
fn review_schema_config() -> SchemaConfig {
    SchemaConfig::new(
        "Local multi-agent code review and validator introspection, dispatched by `op`.",
    )
}

#[async_trait]
impl McpTool for ReviewTool {
    fn name(&self) -> &'static str {
        "review"
    }

    fn description(&self) -> &'static str {
        include_str!("description.md")
    }

    /// The slim WIRE schema advertised over MCP: only the `op` enum, dropping the
    /// heavy CLI-facing keys (`x-operation-schemas` / `x-operation-groups` /
    /// `x-op-signatures` / …). The in-process CLI tree consumes [`Self::schema_full`].
    fn schema(&self) -> serde_json::Value {
        generate_mcp_schema_wire(&REVIEW_OPERATIONS, review_schema_config())
    }

    /// The FULL in-process schema: carries `x-operation-schemas`,
    /// `x-operation-groups`, and `x-op-signatures` for noun/verb CLI generation.
    fn schema_full(&self) -> serde_json::Value {
        generate_mcp_schema_full(&REVIEW_OPERATIONS, review_schema_config())
    }

    fn cli_category(&self) -> Option<&'static str> {
        Some("review")
    }

    fn operations(&self) -> &'static [&'static dyn Operation] {
        let ops: &[&'static dyn Operation] = &REVIEW_OPERATIONS;
        ops
    }

    async fn execute(
        &self,
        arguments: serde_json::Map<String, serde_json::Value>,
        context: &ToolContext,
    ) -> Result<CallToolResult, rmcp::ErrorData> {
        // A missing or empty `op` falls back to [`DEFAULT_OP`], the same
        // constant its match arm dispatches on, so the two cannot diverge.
        let op_str = arguments
            .get("op")
            .and_then(|v| v.as_str())
            .filter(|s| !s.is_empty())
            .unwrap_or(DEFAULT_OP);

        let mut args = arguments.clone();
        args.remove("op");

        match op_str {
            DEFAULT_OP => self.execute_review(Scope::Working, &args, context).await,
            "review file" => {
                let target = required_string_arg(
                    &args,
                    "path",
                    "`review file` requires a `path` (a file path or glob)",
                )?;
                self.execute_review(scope_for_path(&target), &args, context)
                    .await
            }
            "review sha" => {
                let sha = required_string_arg(
                    &args,
                    "sha",
                    "`review sha` requires a `sha` (a commit or range)",
                )?;
                self.execute_review(Scope::Sha(sha), &args, context).await
            }
            "list validators" => {
                // An empty `match` is no filter, not a path that matches nothing
                // — the same treatment an empty `op` gets above.
                let include_rules = bool_arg(&args, "rules", false)
                    .map_err(|e| rmcp::ErrorData::invalid_params(e, None))?;
                let workspace_root = self.session_workspace_root(context);
                let summaries = validators::list_validators(
                    string_arg(&args, "source").as_deref(),
                    string_arg(&args, "match")
                        .as_deref()
                        .filter(|value| !value.is_empty()),
                    include_rules,
                    workspace_root.as_deref(),
                )
                .map_err(validator_op_error)?;
                json_result(&summaries)
            }
            "dump validators" => {
                let paths_value = args.get("paths").ok_or_else(|| {
                    rmcp::ErrorData::invalid_params(
                        "`dump validators` requires `paths` (one example file per extension)",
                        None,
                    )
                })?;
                let workspace_root = self.session_workspace_root(context);
                let response = validators::dump_validators(paths_value, workspace_root.as_deref())
                    .map_err(validator_op_error)?;
                json_result(&response)
            }
            "get validator" => {
                let name = required_string_arg(&args, "name", "`get validator` requires a `name`")?;
                let workspace_root = self.session_workspace_root(context);
                let detail = validators::get_validator(&name, workspace_root.as_deref())
                    .map_err(validator_op_error)?;
                json_result(&detail)
            }
            "check validators" => {
                let workspace_root = self.session_workspace_root(context);
                let response = validators::check_validators(workspace_root.as_deref())
                    .map_err(validator_op_error)?;
                json_result(&response)
            }
            other => {
                // The valid-op list is derived from `REVIEW_OPERATIONS` (the single
                // source of truth) so a new op can never silently diverge from this
                // message.
                let valid_ops = REVIEW_OPERATIONS
                    .iter()
                    .map(|op| format!("'{}'", op.op_string()))
                    .collect::<Vec<_>>()
                    .join(", ");
                Err(rmcp::ErrorData::invalid_params(
                    format!("unknown operation '{other}'. Valid operations: {valid_ops}"),
                    None,
                ))
            }
        }
    }
}

/// Map a [`validators::ValidatorOpError`] to the right MCP error class.
///
/// Caller mistakes (`UnknownValidator`, `MalformedPaths`, `EmptyPaths`) map to
/// `invalid_params`; server-side failures (`Load`, `WriteRulesFile`) map to
/// `internal_error`. The one place the mapping lives, so every validator op
/// classifies errors the same way.
fn validator_op_error(error: validators::ValidatorOpError) -> rmcp::ErrorData {
    use validators::ValidatorOpError;
    match &error {
        ValidatorOpError::UnknownValidator(_)
        | ValidatorOpError::MalformedPaths
        | ValidatorOpError::EmptyPaths => rmcp::ErrorData::invalid_params(error.to_string(), None),
        ValidatorOpError::Load(_) | ValidatorOpError::WriteRulesFile { .. } => {
            rmcp::ErrorData::internal_error(error.to_string(), None)
        }
    }
}

/// Read the required string argument `key`, mapping absence to an
/// `invalid_params` error carrying `requirement`.
///
/// The one place a required-string op input is extracted, so every op arm
/// validates the same way.
fn required_string_arg(
    args: &serde_json::Map<String, serde_json::Value>,
    key: &str,
    requirement: &str,
) -> Result<String, rmcp::ErrorData> {
    string_arg(args, key)
        .ok_or_else(|| rmcp::ErrorData::invalid_params(requirement.to_string(), None))
}

/// Build the [`Scope`] for a `review file` target: a glob when it has glob
/// metacharacters, else a single file path.
fn scope_for_path(target: &str) -> Scope {
    if is_glob_pattern(target) {
        Scope::Glob(target.to_string())
    } else {
        Scope::File(target.to_string())
    }
}

/// Register the operation-based `review` tool with the registry.
///
/// The tool is registered without an agent factory: the loader-read ops
/// (`list`/`dump`/`get`/`check validators`) work immediately. The server attaches a
/// live-agent factory for the three `review` ops where it wires the backend.
pub fn register_review_tools(registry: &mut ToolRegistry) {
    registry.register(ReviewTool::new());
}

/// Register a `review` tool configured with live factories, replacing any bare
/// tool already registered under the `review` name.
///
/// The wiring layer (a crate that may depend on `swissarmyhammer-agent`) builds
/// the production [`AgentFactory`] from the session's `ChatModelConfig` and calls
/// this to swap the loader-only default for a tool whose three `review` ops can
/// drive the engine. `embedder_factory` is `None` to keep the loaded platform
/// embedder default; `concurrency` pins the pool worker count
/// (`review.concurrency`) when set.
///
/// Registration is by tool name, so this overwrites the bare `review` tool the
/// default [`register_review_tools`] installed.
pub fn register_review_tool_with_factories(
    registry: &mut ToolRegistry,
    agent_factory: AgentFactory,
    embedder_factory: Option<EmbedderFactory>,
    concurrency: Option<usize>,
) {
    let mut tool = ReviewTool::new()
        .with_agent_factory(agent_factory)
        .with_concurrency(concurrency);
    if let Some(embedder) = embedder_factory {
        tool = tool.with_embedder_factory(embedder);
    }
    registry.register(tool);
}

/// Register a `review` tool whose doctor surface reports on `workspace_root`,
/// replacing any bare tool already registered under the `review` name.
///
/// `sah doctor` diagnoses one workspace and reaches the tool through
/// [`Doctorable`](swissarmyhammer_common::health::Doctorable), which carries no
/// session, so the doctor collector resolves the workspace root once and pins it
/// here. Every MCP op still takes its root from the calling session.
///
/// Registration is by tool name, so this overwrites the bare `review` tool the
/// default [`register_review_tools`] installed.
pub fn register_review_tool_for_workspace(
    registry: &mut ToolRegistry,
    workspace_root: std::path::PathBuf,
) {
    registry.register(ReviewTool::new().with_doctor_workspace_root(Some(workspace_root)));
}

#[cfg(test)]
mod tests;
