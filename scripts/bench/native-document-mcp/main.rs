//! Synthetic benchmark host: one `gaze_read_file` dispatch and a fresh Session per input path.
//! Uses the profile of `gaze mcp serve`; only the host can restore, never the agent.
use async_trait::async_trait;
use gaze_mcp_core::*;
use serde_json::{json, Value};
use std::io::{self, BufRead, Write};
use std::sync::atomic::{AtomicUsize, Ordering};

struct Auth;
#[async_trait]
impl AuthHook for Auth {
    async fn authorize_agent(&self, _: &Principal, _: &str) -> Result<(), AuthError> {
        Ok(())
    }
    async fn authorize_operator(&self, _: &Principal, _: &str) -> Result<(), AuthError> {
        Err(AuthError::MissingHook)
    }
}

#[derive(Default)]
struct Store {
    begin: AtomicUsize,
    finish: AtomicUsize,
    fail: AtomicUsize,
}
#[async_trait]
impl ManifestStore for Store {
    async fn begin_call(&self, context: BeginCallContext<'_>) -> Result<CallHandle, ManifestError> {
        self.begin.fetch_add(1, Ordering::SeqCst);
        Ok(CallHandle::new(context.call_id))
    }
    async fn finish_call(&self, _: CallHandle, _: SnapshotRef) -> Result<(), ManifestError> {
        self.finish.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
    async fn fail_call(&self, _: CallHandle, _: FailureReason) -> Result<(), ManifestError> {
        self.fail.fetch_add(1, Ordering::SeqCst);
        Ok(())
    }
}

async fn read(
    path: &str,
    registry: &ToolRegistry,
    core: &gaze_assembly::CorePipeline,
) -> Result<Value, Box<dyn std::error::Error>> {
    let session = gaze::Session::new(gaze::Scope::Conversation("synthetic-pdf-benchmark".into()))?;
    let store = Store::default();
    let policy = SessionIdPolicy::default_strict();
    let result = PiiEnvelope::new(
        registry,
        &Auth,
        &store,
        core.pipeline(),
        &session,
        core.locale_chain().as_slice(),
        &policy,
    )
    .with_context_policy(core.policy(), core.rulepacks())
    .with_dictionaries(core.dictionaries())
    .dispatch(
        &Principal::new("synthetic-agent"),
        "gaze_read_file",
        json!({ "path": path }),
        None,
        HostContextSelection::Absent,
    )
    .await;
    let payload = match result {
        Ok(response) => response.payload,
        Err(error) => return Ok(json!({ "error": error.to_string() })),
    };
    let markdown = payload["clean_markdown"]
        .as_str()
        .ok_or("response has no clean_markdown")?;
    let (_, body) = markdown
        .split_once("---\n\n")
        .ok_or("response has no document body")?;
    // Restore from the exported owner session, as a separate process would.
    let owner = gaze::Session::import(session.export()?)?;
    let entries = owner
        .snapshot_entries()
        .into_iter()
        .map(|entry| json!({"token": entry.token, "raw": entry.raw, "class": entry.class.to_canonical_str()}))
        .collect::<Vec<_>>();
    Ok(json!({
        "body": body,
        "metadata": payload["file_metadata"],
        "entries": entries,
        "restored": owner.restore_strict_text(body).ok(),
        "audit": [
            store.begin.load(Ordering::SeqCst),
            store.finish.load(Ordering::SeqCst),
            store.fail.load(Ordering::SeqCst),
        ],
    }))
}

#[tokio::main]
async fn main() -> Result<(), Box<dyn std::error::Error>> {
    let mut registry = ToolRegistry::new();
    gaze_document::mcp::register_tools(&mut registry, gaze_document::mcp::GazeReadOpts::default())?;
    let core = gaze_assembly::CorePipelineConfig::new().build()?;
    for path in io::stdin().lock().lines() {
        let response = read(&path?, &registry, &core).await?;
        println!("{response}");
        io::stdout().flush()?;
    }
    Ok(())
}
