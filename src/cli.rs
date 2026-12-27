use std::io::{Read, Write};
use std::path::{Path, PathBuf};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use base64::Engine as _;
use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use clap::{Parser, Subcommand, ValueEnum};
use serde_json::{Value, json};

use crate::client::AgentClient;
use crate::contract::{NativeContract, PairingEnvelope};
use crate::error::{AgentError, AgentResult};
use crate::launch::{self, PendingEditor};
use crate::process::{start_bridge_process, stop_owned_process};
use crate::server::{BridgeServerOptions, GifGunBridgeServer, PairingSetup};
use crate::session::{
    AgentSessionRecord, SessionStatus, SessionStore, StartupRecord, random_secret,
};

const STARTUP_TIMEOUT: Duration = Duration::from_secs(5);
const STARTUP_POLL: Duration = Duration::from_millis(100);
const RENDER_POLL: Duration = Duration::from_millis(500);
const WORKFLOW_HELP: &str = "Efficient workflow:\n  1. Run 'capabilities --list' once.\n  2. Request full definitions only for capabilities needed by the task.\n  3. Run 'state --summary' before a coherent edit batch.\n  4. Use the returned revision for the first document command.\n  5. Chain the revision from each successful command.\n  6. Refresh state only after an external editor change or revision conflict.\n  7. Do not start the same asynchronous operation while it is active.\n  8. Use direct command diagnostics before other investigation.\n\nThe executable help, capability data, state, and errors are the complete runtime interface. Never inspect GifGun Online or GifGun Agent source code. If this interface is insufficient, report the missing runtime guidance.";

#[derive(Debug, Parser)]
#[command(
    name = "gifgun-agent",
    version,
    about = "Private local bridge for GifGun Online",
    after_help = WORKFLOW_HELP
)]
pub struct Arguments {
    #[arg(long, global = true, allow_hyphen_values = true)]
    session: Option<String>,
    #[command(subcommand)]
    command: Option<Command>,
}

#[derive(Debug, Subcommand)]
enum Command {
    /// Open a workspace console and keep its bridge alive until the console closes.
    Launch {
        #[arg(long)]
        no_browser: bool,
        #[arg(long, default_value = launch::APP_URL)]
        app_url: String,
    },
    /// Pair with the open GifGun tab. Read the complete pairing instruction from stdin.
    Pair,
    /// Open a visible editor in a new isolated workspace. Use its sessionId for every later command.
    Open {
        /// Create the session and return its editor URL without opening the system browser.
        #[arg(long)]
        no_browser: bool,
        /// Use the official editor or an explicit loopback editor at /app.
        #[arg(long, default_value = launch::APP_URL)]
        app_url: String,
    },
    /// Show the current local bridge and browser connection state.
    Status,
    /// Inspect browser capabilities. Use a bounded view unless complete output is required.
    Capabilities {
        /// Return operation identity, purpose, class, and preconditions without schemas.
        #[arg(long, conflicts_with_all = ["id", "full"])]
        list: bool,
        /// Return the complete runtime definition for one capability. Repeat as required.
        #[arg(long, value_name = "CAPABILITY", conflicts_with_all = ["list", "full"])]
        id: Vec<String>,
        /// Return every complete capability definition.
        #[arg(long, conflicts_with_all = ["list", "id"])]
        full: bool,
    },
    /// Inspect browser editor state. Use a bounded summary unless complete content is required.
    State {
        /// Omit animation source, cue text, media URLs, and other large layer content.
        #[arg(long, conflicts_with = "full")]
        summary: bool,
        /// Return the complete projected editor state.
        #[arg(long, conflicts_with = "summary")]
        full: bool,
    },
    /// Run one capability. Read one capability input JSON value from stdin.
    #[command(
        after_help = "Document commands require --revision. Start a coherent edit batch with the revision from 'state --summary'. Chain the revision from each successful response into the next document command. Refresh state only after an external editor change or a revision conflict."
    )]
    Call {
        /// Runtime capability ID.
        capability: String,
        /// Current editor revision for a document command.
        #[arg(long)]
        revision: Option<u64>,
    },
    /// Transfer one local file to the browser for a bounded editor operation.
    Upload {
        path: PathBuf,
        #[arg(long, value_enum, default_value_t = UploadPurpose::Source)]
        purpose: UploadPurpose,
        #[arg(long)]
        layer: Option<String>,
    },
    /// Start a render, wait for a terminal result, and optionally save it.
    #[command(
        after_help = "This command waits for a completed, failed, or canceled result. Do not start another render or issue separate render status calls while it is active."
    )]
    Render {
        #[arg(long)]
        output: Option<PathBuf>,
        #[arg(long)]
        overwrite: bool,
    },
    /// Save a completed render result.
    Save {
        path: PathBuf,
        #[arg(long)]
        overwrite: bool,
    },
    /// Open or save a self-contained GifGun project file.
    Project {
        #[command(subcommand)]
        command: ProjectCommand,
    },
    /// Stop the selected local bridge session and remove its local session record.
    Disconnect,
    #[command(hide = true)]
    Serve {
        #[arg(long)]
        startup: PathBuf,
        #[arg(long)]
        ready: bool,
        #[arg(long)]
        owned: bool,
    },
}

#[derive(Clone, Copy, Debug, Default, Eq, PartialEq, ValueEnum)]
enum UploadPurpose {
    #[default]
    Source,
    Media,
    Replace,
}

#[derive(Debug, Subcommand)]
enum ProjectCommand {
    /// Open a project file and wait for a terminal result.
    #[command(
        after_help = "This command waits for a completed, failed, or canceled result. Do not start another project-file operation while it is active."
    )]
    Open { path: PathBuf },
    /// Save a project file and wait for a terminal result.
    #[command(
        after_help = "This command waits for a completed, failed, or canceled result. Do not start another project-file operation while it is active."
    )]
    Save {
        path: PathBuf,
        #[arg(long)]
        overwrite: bool,
    },
}

pub async fn run() -> AgentResult<()> {
    let arguments = std::env::args_os().collect::<Vec<_>>();
    if arguments.len() == 2 && matches!(arguments[1].to_str(), Some("--version" | "-V")) {
        let contract = NativeContract::load_embedded()?;
        println!(
            "gifgun-agent {}\ncontract {}",
            env!("CARGO_PKG_VERSION"),
            contract.digest()
        );
        return Ok(());
    }
    run_with(Arguments::parse_from(arguments)).await
}

async fn run_with(arguments: Arguments) -> AgentResult<()> {
    if arguments.command.is_none() && arguments.session.is_some() {
        return Err(AgentError::Cli(
            "select a command when using --session".into(),
        ));
    }
    match arguments.command.unwrap_or(Command::Launch {
        no_browser: false,
        app_url: launch::APP_URL.to_owned(),
    }) {
        Command::Launch {
            no_browser,
            app_url,
        } => {
            if arguments.session.is_some() {
                return Err(AgentError::Cli(
                    "launch creates a new session; do not pass --session".into(),
                ));
            }
            crate::console::run(&app_url, no_browser).await
        }
        Command::Pair => pair().await,
        Command::Serve {
            startup,
            ready,
            owned,
        } => serve(startup, ready, owned).await,
        Command::Open {
            no_browser,
            app_url,
        } => {
            if arguments.session.is_some() {
                return Err(AgentError::Cli(
                    "open creates a new session; do not pass --session to this command".into(),
                ));
            }
            open_editor(&app_url, no_browser)
        }
        Command::Status => status(arguments.session.as_deref()).await,
        Command::Capabilities { list, id, full } => {
            capabilities(arguments.session.as_deref(), list, &id, full).await
        }
        Command::State { summary, full } => {
            state(arguments.session.as_deref(), summary, full).await
        }
        Command::Call {
            capability,
            revision,
        } => {
            let input = read_stdin_json()?;
            invoke_selected(arguments.session.as_deref(), &capability, input, revision).await
        }
        Command::Upload {
            path,
            purpose,
            layer,
        } => upload(arguments.session.as_deref(), &path, purpose, layer).await,
        Command::Render { output, overwrite } => {
            render(arguments.session.as_deref(), output.as_deref(), overwrite).await
        }
        Command::Save { path, overwrite } => {
            save(arguments.session.as_deref(), &path, overwrite).await
        }
        Command::Project { command } => match command {
            ProjectCommand::Open { path } => {
                project_open(arguments.session.as_deref(), &path).await
            }
            ProjectCommand::Save { path, overwrite } => {
                project_save(arguments.session.as_deref(), &path, overwrite).await
            }
        },
        Command::Disconnect => disconnect(arguments.session.as_deref()).await,
    }
}

async fn pair() -> AgentResult<()> {
    let raw = read_stdin()?;
    if raw.is_empty() {
        return Err(AgentError::Cli(
            "paste the GifGun pairing instruction on stdin".into(),
        ));
    }
    let contract = NativeContract::load_embedded()?;
    let (envelope, envelope_value) = decode_instruction(&contract, &raw)?;
    if envelope.expires_at <= now_millis() {
        return Err(AgentError::Cli(
            "the GifGun pairing instruction has expired".into(),
        ));
    }
    contract
        .check_compatibility(&envelope.compatibility)
        .map_err(|_| {
            AgentError::Cli(
                "this native bridge is incompatible with the open GifGun tab; download the required version and retry pairing".into(),
            )
        })?;

    let store = SessionStore::discover()?;
    if let Ok(current) = store.current_session_id()
        && let Ok(known) = store.read_session(Some(&current))
        && AgentClient::new(known)?
            .get("/v1/agent/status")
            .await
            .is_ok()
    {
        return Err(AgentError::Cli(
            "disconnect the current GifGun agent session before pairing again".into(),
        ));
    }
    let mut session =
        AgentSessionRecord::new(random_secret(18)?, envelope.port, random_secret(32)?);
    store.write_session(&session)?;
    if let Err(error) = store.set_current(&session.session_id) {
        let _ = store.remove_session(&session.session_id);
        return Err(error);
    }
    let startup = StartupRecord {
        envelope: envelope_value,
        session: session.clone(),
        launch_origin: None,
    };
    let startup_path = match store.write_startup(&startup) {
        Ok(path) => path,
        Err(error) => {
            let _ = store.remove_session(&session.session_id);
            return Err(error);
        }
    };
    let executable = match std::env::current_exe() {
        Ok(path) => path,
        Err(error) => {
            let _ = store.remove_session(&session.session_id);
            return Err(error.into());
        }
    };
    let mut child = match start_bridge_process(
        &executable,
        &startup_path,
        &store.log_path(&session.session_id),
    ) {
        Ok(child) => child,
        Err(error) => {
            let _ = store.remove_session(&session.session_id);
            return Err(error);
        }
    };
    session.pid = Some(child.id());
    if let Err(error) = store.write_session(&session) {
        let _ = stop_owned_process(&mut child);
        let _ = store.remove_session(&session.session_id);
        return Err(error);
    }

    let client = match AgentClient::new(session.clone()) {
        Ok(client) => client,
        Err(error) => {
            let _ = stop_owned_process(&mut child);
            let _ = store.remove_session(&session.session_id);
            return Err(error);
        }
    };
    match wait_for_bridge(&client, &mut child).await {
        Ok(bridge_status) => {
            session.status = SessionStatus::Waiting;
            store.write_session(&session)?;
            output(json!({
                "sessionId": session.session_id,
                "port": session.port,
                "status": bridge_status.get("status").cloned().unwrap_or(Value::String("waiting".into())),
                "next": "Approve the detected local agent in the open GifGun tab."
            }))
        }
        Err(error) => {
            let _ = stop_owned_process(&mut child);
            let _ = store.remove_session(&session.session_id);
            Err(error)
        }
    }
}

fn open_editor(app: &str, no_browser: bool) -> AgentResult<()> {
    let pending = PendingEditor::start(app, no_browser, false)?;
    output(
        json!({ "sessionId": pending.session_id, "workspaceId": pending.session_id, "port": pending.port, "status": "waiting", "editorUrl": pending.editor_url.as_str(), "next": "Sign in to the editor if needed. It connects without approval. Use --session with this sessionId for every command." }),
    )?;
    pending.detach()
}

async fn serve(startup_path: PathBuf, ready: bool, owned: bool) -> AgentResult<()> {
    let store = SessionStore::discover()?;
    let startup = store.consume_startup(&startup_path)?;
    let contract = NativeContract::load_embedded()?;
    let mut session = startup.session;
    if owned && (!ready || startup.launch_origin.is_none()) {
        return Err(AgentError::Cli(
            "an owned bridge requires a managed startup channel".into(),
        ));
    }
    let pairing = if let Some(expected_origin) = startup.launch_origin {
        if !ready {
            return Err(AgentError::Cli(
                "a managed launch requires its startup channel".into(),
            ));
        }
        PairingSetup::Launch {
            expected_origin,
            workspace_id: session
                .workspace_id
                .clone()
                .ok_or_else(|| AgentError::State("the managed workspace is missing".into()))?,
        }
    } else {
        if ready {
            return Err(AgentError::Cli(
                "this startup channel is not for a managed launch".into(),
            ));
        }
        contract
            .validate_pairing(&startup.envelope)
            .map_err(|_| AgentError::Cli("startup pairing envelope is invalid".into()))?;
        let envelope: PairingEnvelope = serde_json::from_value(startup.envelope)
            .map_err(|_| AgentError::Cli("startup pairing envelope is malformed".into()))?;
        PairingSetup::Instruction(envelope)
    };
    let server = match GifGunBridgeServer::start(BridgeServerOptions {
        port: session.port,
        pairing,
        agent_token: session.agent_token.clone(),
        session_id: session.session_id.clone(),
        command_timeout: Duration::from_secs(60),
        session_expires_at: session.expires_at,
    })
    .await
    {
        Ok(server) => server,
        Err(error) => {
            let _ = store.remove_session(&session.session_id);
            return Err(error);
        }
    };
    session.pid = Some(std::process::id());
    session.port = server.address().port();
    session.status = SessionStatus::Waiting;
    if let Err(error) = store.write_session(&session) {
        let _ = server.close().await;
        let _ = store.remove_session(&session.session_id);
        return Err(error);
    }

    if ready {
        let confirmed = (|| -> AgentResult<bool> {
            output(json!({ "sessionId": session.session_id, "port": session.port }))?;
            let mut line = String::new();
            std::io::stdin().read_line(&mut line)?;
            Ok(line == "ready\n")
        })();
        if !matches!(confirmed, Ok(true)) {
            let _ = server.close().await;
            let _ = store.remove_session(&session.session_id);
            return Err(AgentError::State(
                "the launch owner closed before startup was complete".into(),
            ));
        }
    }

    let mut owner_loss = None;
    if owned {
        let (closed, lost_owner) = tokio::sync::oneshot::channel();
        std::thread::spawn(move || {
            let _ = std::io::stdin().read_line(&mut String::new());
            let _ = closed.send(());
        });
        owner_loss = Some(lost_owner);
        let shutdown = server.shutdown_handle();
        let mut status = server.launcher_status();
        tokio::spawn(async move {
            loop {
                let current = *status.borrow_and_update();
                if output(serde_json::to_value(current).expect("launcher status")).is_err() {
                    shutdown.close().await;
                    return;
                }
                if current == crate::server::LauncherStatus::Stopped
                    || status.changed().await.is_err()
                {
                    return;
                }
            }
        });
    }

    let shutdown = server.shutdown_handle();
    tokio::spawn(async move {
        if tokio::signal::ctrl_c().await.is_ok() {
            shutdown.close().await;
        }
    });
    let shutdown = server.shutdown_handle();
    let result = if let Some(lost_owner) = owner_loss {
        tokio::select! {
            result = server.wait() => result,
            _ = lost_owner => {
                // Owner loss also stops requests whose bodies have not arrived.
                // Remove this daemon's files before its runtime closes the sockets.
                shutdown.close().await;
                Ok(())
            }
        }
    } else {
        server.wait().await
    };
    let cleanup = store.remove_session(&session.session_id);
    result?;
    cleanup
}

async fn status(selected: Option<&str>) -> AgentResult<()> {
    let store = SessionStore::discover()?;
    let session = store.read_session(selected)?;
    let value = AgentClient::new(session)?.get("/v1/agent/status").await?;
    // A late reply must not recreate a session removed by its owner.
    output(value)
}

async fn capabilities(
    selected: Option<&str>,
    list: bool,
    ids: &[String],
    full: bool,
) -> AgentResult<()> {
    let response =
        invoke_selected_value(selected, "editor.get_capabilities", json!({}), None).await?;
    let projected = if full || (!list && ids.is_empty()) {
        response
    } else if list {
        capability_list(response)?
    } else {
        selected_capabilities(response, ids)?
    };
    output(projected)
}

async fn state(selected: Option<&str>, summary: bool, full: bool) -> AgentResult<()> {
    let response = invoke_selected_value(selected, "editor.get_state", json!({}), None).await?;
    let projected = if full || !summary {
        response
    } else {
        state_summary(response)?
    };
    output(projected)
}

fn capability_list(mut response: Value) -> AgentResult<Value> {
    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        return Ok(response);
    }
    let capabilities = response
        .get("result")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            AgentError::Bridge("the browser capability response is incomplete".into())
        })?;
    let projected = capabilities
        .iter()
        .map(|capability| {
            project_fields(
                capability,
                &[
                    "id",
                    "title",
                    "description",
                    "surface",
                    "operationClass",
                    "destructive",
                    "affectedMode",
                    "preconditions",
                ],
            )
        })
        .collect();
    response["result"] = Value::Array(projected);
    Ok(response)
}

fn selected_capabilities(mut response: Value, ids: &[String]) -> AgentResult<Value> {
    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        return Ok(response);
    }
    let capabilities = response
        .get("result")
        .and_then(Value::as_array)
        .ok_or_else(|| {
            AgentError::Bridge("the browser capability response is incomplete".into())
        })?;
    let mut selected = Vec::with_capacity(ids.len());
    for id in ids {
        let capability = capabilities
            .iter()
            .find(|capability| capability.get("id").and_then(Value::as_str) == Some(id))
            .ok_or_else(|| {
                AgentError::Cli(format!(
                    "the connected editor does not report capability {id}"
                ))
            })?;
        selected.push(capability.clone());
    }
    response["result"] = Value::Array(selected);
    Ok(response)
}

fn state_summary(mut response: Value) -> AgentResult<Value> {
    if response.get("ok").and_then(Value::as_bool) != Some(true) {
        return Ok(response);
    }
    let state = response
        .get("result")
        .ok_or_else(|| AgentError::Bridge("the browser state response is incomplete".into()))?;
    let scene = state
        .pointer("/advanced/scene")
        .ok_or_else(|| AgentError::Bridge("the browser state response is incomplete".into()))?;
    let layers = scene
        .get("layers")
        .and_then(Value::as_array)
        .ok_or_else(|| AgentError::Bridge("the browser state response is incomplete".into()))?
        .iter()
        .map(layer_summary)
        .collect();

    let mut scene_summary = project_fields(scene, &["version", "canvas", "timeline"]);
    scene_summary["layers"] = Value::Array(layers);

    let advanced = state
        .get("advanced")
        .ok_or_else(|| AgentError::Bridge("the browser state response is incomplete".into()))?;
    let mut advanced_summary = project_fields(advanced, &["personCutoutReadiness"]);
    advanced_summary["scene"] = scene_summary;

    let mut summary = project_fields(
        state,
        &[
            "contractDigest",
            "revision",
            "revisionEpoch",
            "mode",
            "readiness",
            "basic",
            "export",
            "preview",
            "render",
            "history",
        ],
    );
    if let Some(source) = state.get("source") {
        summary["source"] = if source.is_null() {
            Value::Null
        } else {
            project_fields(
                source,
                &[
                    "id", "name", "type", "size", "duration", "fps", "width", "height", "restored",
                ],
            )
        };
    }
    summary["advanced"] = advanced_summary;
    response["result"] = summary;
    Ok(response)
}

fn layer_summary(layer: &Value) -> Value {
    let mut summary = project_fields(
        layer,
        &[
            "id", "type", "name", "visible", "locked", "start", "end", "x", "y", "width", "height",
            "rotation", "opacity",
        ],
    );
    match layer.get("type").and_then(Value::as_str) {
        Some("animation") => {
            summary["sourceBytes"] = json!({
                "html": layer.get("html").and_then(Value::as_str).map_or(0, str::len),
                "css": layer.get("css").and_then(Value::as_str).map_or(0, str::len),
                "javascript": layer.get("javascript").and_then(Value::as_str).map_or(0, str::len),
            });
        }
        Some("caption") => {
            summary["cueCount"] = json!(
                layer
                    .get("cues")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len)
            );
        }
        Some("media") => {
            for field in ["mediaName", "mediaType", "mediaDuration", "muted"] {
                if let Some(value) = layer.get(field) {
                    summary[field] = value.clone();
                }
            }
            if let Some(clips) = layer.get("clips").and_then(Value::as_array) {
                summary["clipCount"] = json!(clips.len());
            }
        }
        _ => {}
    }
    summary
}

fn project_fields(value: &Value, fields: &[&str]) -> Value {
    let mut projected = serde_json::Map::new();
    for field in fields {
        if let Some(field_value) = value.get(*field) {
            projected.insert((*field).to_owned(), field_value.clone());
        }
    }
    Value::Object(projected)
}

async fn invoke_selected(
    selected: Option<&str>,
    capability_id: &str,
    input: Value,
    expected_revision: Option<u64>,
) -> AgentResult<()> {
    output(invoke_selected_value(selected, capability_id, input, expected_revision).await?)
}

async fn invoke_selected_value(
    selected: Option<&str>,
    capability_id: &str,
    input: Value,
    expected_revision: Option<u64>,
) -> AgentResult<Value> {
    let store = SessionStore::discover()?;
    let session = store.read_session(selected)?;
    let client = AgentClient::new(session)?;
    let contract = NativeContract::load_embedded()?;
    send_command(&client, &contract, capability_id, input, expected_revision).await
}

async fn send_command(
    client: &AgentClient,
    contract: &NativeContract,
    capability_id: &str,
    input: Value,
    expected_revision: Option<u64>,
) -> AgentResult<Value> {
    contract
        .validate_capability_input(capability_id, &input)
        .map_err(|error| AgentError::Cli(error.message.into()))?;
    let mut envelope = json!({
        "protocol": contract.protocol(),
        "contractDigest": contract.digest(),
        "requestId": random_secret(18)?,
        "capabilityId": capability_id,
        "input": input,
    });
    if let Some(revision) = expected_revision {
        envelope["expectedRevision"] = json!(revision);
    }
    contract
        .validate_command(&envelope)
        .map_err(|error| AgentError::Cli(error.message.into()))?;
    let response = client.post("/v1/agent/command", envelope).await?;
    contract
        .validate_result(&response)
        .map_err(|_| AgentError::Bridge("the browser returned an invalid command result".into()))?;
    Ok(response)
}

async fn upload(
    selected: Option<&str>,
    path: &Path,
    purpose: UploadPurpose,
    layer: Option<String>,
) -> AgentResult<()> {
    let store = SessionStore::discover()?;
    let client = AgentClient::new(store.read_session(selected)?)?;
    let contract = NativeContract::load_embedded()?;
    let path = path_for_bridge(path)?;
    let reservation = client
        .post("/v1/agent/transfers/upload", json!({"path": path}))
        .await?;
    let transfer_id = response_string(&reservation, "transferId")?;
    let state = send_command(&client, &contract, "editor.get_state", json!({}), None).await?;
    let revision = response_revision(&state)?;
    let (capability, input) = match purpose {
        UploadPurpose::Source => {
            let source_loaded = !state
                .get("result")
                .and_then(|result| result.get("source"))
                .is_none_or(Value::is_null);
            (
                if source_loaded {
                    "project.replace_source"
                } else {
                    "project.load_source"
                },
                json!({"transferId": transfer_id}),
            )
        }
        UploadPurpose::Media => ("layer.add_media", json!({"transferId": transfer_id})),
        UploadPurpose::Replace => {
            let layer = layer.ok_or_else(|| {
                AgentError::Cli("replacing media requires --layer <layer-id>".into())
            })?;
            (
                "layer.replace_media",
                json!({"layerId": layer, "transferId": transfer_id}),
            )
        }
    };
    output(send_command(&client, &contract, capability, input, Some(revision)).await?)
}

async fn reserve_output(client: &AgentClient, path: &Path, overwrite: bool) -> AgentResult<String> {
    let path = path_for_bridge(path)?;
    let reservation = client
        .post(
            "/v1/agent/transfers/output",
            json!({"path": path, "overwrite": overwrite}),
        )
        .await?;
    Ok(response_string(&reservation, "transferId")?.to_owned())
}

async fn save(selected: Option<&str>, path: &Path, overwrite: bool) -> AgentResult<()> {
    let store = SessionStore::discover()?;
    let client = AgentClient::new(store.read_session(selected)?)?;
    let contract = NativeContract::load_embedded()?;
    let transfer_id = reserve_output(&client, path, overwrite).await?;
    output(
        send_command(
            &client,
            &contract,
            "render.save",
            json!({"transferId": transfer_id}),
            None,
        )
        .await?,
    )
}

async fn wait_for_project_file(
    client: &AgentClient,
    contract: &NativeContract,
    mut state: Value,
) -> AgentResult<Value> {
    if state.get("ok").and_then(Value::as_bool) != Some(true) {
        return Ok(state);
    }
    loop {
        let status = state
            .get("result")
            .and_then(|result| result.get("status"))
            .and_then(Value::as_str);
        if matches!(status, Some("completed" | "failed" | "canceled")) {
            return Ok(state);
        }
        tokio::time::sleep(RENDER_POLL).await;
        state = send_command(client, contract, "project.get_file_status", json!({}), None).await?;
    }
}

async fn project_open(selected: Option<&str>, path: &Path) -> AgentResult<()> {
    let store = SessionStore::discover()?;
    let client = AgentClient::new(store.read_session(selected)?)?;
    let contract = NativeContract::load_embedded()?;
    let path = path_for_bridge(path)?;
    let reservation = client
        .post("/v1/agent/transfers/upload", json!({"path": path}))
        .await?;
    let transfer_id = response_string(&reservation, "transferId")?;
    let state = send_command(&client, &contract, "editor.get_state", json!({}), None).await?;
    let started = send_command(
        &client,
        &contract,
        "project.open_file",
        json!({"transferId": transfer_id, "confirmation": true}),
        Some(response_revision(&state)?),
    )
    .await?;
    output(wait_for_project_file(&client, &contract, started).await?)
}

async fn project_save(selected: Option<&str>, path: &Path, overwrite: bool) -> AgentResult<()> {
    let store = SessionStore::discover()?;
    let client = AgentClient::new(store.read_session(selected)?)?;
    let contract = NativeContract::load_embedded()?;
    let transfer_id = reserve_output(&client, path, overwrite).await?;
    let state = send_command(&client, &contract, "editor.get_state", json!({}), None).await?;
    let started = send_command(
        &client,
        &contract,
        "project.save_file",
        json!({"transferId": transfer_id}),
        Some(response_revision(&state)?),
    )
    .await?;
    output(wait_for_project_file(&client, &contract, started).await?)
}

async fn render(
    selected: Option<&str>,
    output_path: Option<&Path>,
    overwrite: bool,
) -> AgentResult<()> {
    let store = SessionStore::discover()?;
    let client = AgentClient::new(store.read_session(selected)?)?;
    let contract = NativeContract::load_embedded()?;
    let state = send_command(&client, &contract, "editor.get_state", json!({}), None).await?;
    let mut terminal = send_command(
        &client,
        &contract,
        "render.start",
        json!({}),
        Some(response_revision(&state)?),
    )
    .await?;
    if terminal.get("ok").and_then(Value::as_bool) != Some(true) {
        return output(terminal);
    }
    loop {
        let status = terminal
            .get("result")
            .and_then(|result| result.get("status"))
            .and_then(Value::as_str);
        if matches!(status, Some("completed" | "failed" | "canceled")) {
            break;
        }
        tokio::time::sleep(RENDER_POLL).await;
        terminal = send_command(&client, &contract, "render.get_status", json!({}), None).await?;
    }
    if terminal
        .get("result")
        .and_then(|result| result.get("status"))
        .and_then(Value::as_str)
        == Some("completed")
        && let Some(path) = output_path
    {
        let transfer_id = reserve_output(&client, path, overwrite).await?;
        terminal = send_command(
            &client,
            &contract,
            "render.save",
            json!({"transferId": transfer_id}),
            None,
        )
        .await?;
    }
    output(terminal)
}

async fn disconnect(selected: Option<&str>) -> AgentResult<()> {
    let store = SessionStore::discover()?;
    let session = store.read_session(selected)?;
    let client = AgentClient::new(session.clone())?;
    // The daemon owns cleanup after it accepts the disconnect. Do not race its file removal.
    if client
        .post("/v1/agent/disconnect", json!({}))
        .await
        .is_err()
    {
        store.remove_session(&session.session_id)?;
    }
    output(json!({"sessionId": session.session_id, "status": "disconnected"}))
}

async fn wait_for_bridge(
    client: &AgentClient,
    child: &mut std::process::Child,
) -> AgentResult<Value> {
    let deadline = tokio::time::Instant::now() + STARTUP_TIMEOUT;
    loop {
        if child.try_wait()?.is_some() {
            return Err(AgentError::Bridge(
                "the native bridge could not start; the selected loopback port may be unavailable"
                    .into(),
            ));
        }
        match client.get("/v1/agent/status").await {
            Ok(value) => return Ok(value),
            Err(_) if tokio::time::Instant::now() < deadline => {
                tokio::time::sleep(STARTUP_POLL).await;
            }
            Err(error) => return Err(error),
        }
    }
}

pub fn decode_instruction(
    contract: &NativeContract,
    input: &str,
) -> AgentResult<(PairingEnvelope, Value)> {
    let trimmed = input.trim();
    let lowercase = trimmed.to_ascii_lowercase();
    let encoded = lowercase
        .find("pairing envelope:")
        .map(|index| &trimmed[index + "pairing envelope:".len()..])
        .unwrap_or(trimmed)
        .trim();
    let decoded = URL_SAFE_NO_PAD
        .decode(encoded)
        .map_err(|_| AgentError::Cli("the pairing instruction is malformed".into()))?;
    let value: Value = serde_json::from_slice(&decoded)
        .map_err(|_| AgentError::Cli("the pairing instruction is malformed".into()))?;
    contract.validate_pairing(&value).map_err(|_| {
        AgentError::Cli("the pairing instruction does not match this bridge".into())
    })?;
    let envelope = serde_json::from_value(value.clone())
        .map_err(|_| AgentError::Cli("the pairing instruction is malformed".into()))?;
    Ok((envelope, value))
}

fn read_stdin() -> AgentResult<String> {
    let mut value = String::new();
    std::io::stdin().read_to_string(&mut value)?;
    Ok(value.trim().to_owned())
}

fn read_stdin_json() -> AgentResult<Value> {
    let input = read_stdin()?;
    if input.is_empty() {
        return Ok(json!({}));
    }
    serde_json::from_str(&input)
        .map_err(|_| AgentError::Cli("stdin must contain one valid JSON value".into()))
}

fn output(value: Value) -> AgentResult<()> {
    let mut stdout = std::io::stdout().lock();
    serde_json::to_writer(&mut stdout, &value)
        .map_err(|_| AgentError::Cli("command output could not be serialized".into()))?;
    stdout.write_all(b"\n")?;
    Ok(())
}

fn response_string<'a>(value: &'a Value, field: &str) -> AgentResult<&'a str> {
    value
        .get(field)
        .and_then(Value::as_str)
        .ok_or_else(|| AgentError::Bridge("the local bridge response is incomplete".into()))
}

fn response_revision(value: &Value) -> AgentResult<u64> {
    value
        .get("revision")
        .and_then(Value::as_u64)
        .ok_or_else(|| AgentError::Bridge("the browser response has no revision".into()))
}

fn path_for_bridge(path: &Path) -> AgentResult<String> {
    path.to_str()
        .map(str::to_owned)
        .ok_or_else(|| AgentError::Cli("the local path is not valid UTF-8".into()))
}

fn now_millis() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .unwrap_or_default()
        .as_millis()
        .try_into()
        .unwrap_or(u64::MAX)
}

#[cfg(test)]
mod tests {
    use super::*;

    #[tokio::test]
    async fn no_arguments_select_the_console_but_a_session_requires_a_command() {
        assert!(
            Arguments::try_parse_from(["gifgun-agent"])
                .unwrap()
                .command
                .is_none()
        );
        let arguments =
            Arguments::try_parse_from(["gifgun-agent", "--session", "session-owned"]).unwrap();
        assert!(run_with(arguments).await.is_err());
    }

    #[test]
    fn capability_list_omits_schemas_and_selection_keeps_requested_definitions() {
        let response = json!({
            "ok": true,
            "requestId": "request-1",
            "revision": 7,
            "result": [
                {
                    "id": "editor.get_state",
                    "title": "Inspect editor state",
                    "description": "Read editor state.",
                    "surface": "editor",
                    "operationClass": "query",
                    "history": "none",
                    "parity": "agent",
                    "preconditions": [],
                    "inputSchema": {"type": "object"},
                    "resultSchema": {"type": "object"}
                },
                {
                    "id": "layer.add_animation",
                    "title": "Add Animation layer",
                    "description": "Add one Animation layer.",
                    "surface": "layer",
                    "operationClass": "document",
                    "history": "record",
                    "parity": "agent",
                    "affectedMode": "advanced",
                    "preconditions": ["project_hydrated"],
                    "inputSchema": {"type": "object"},
                    "resultSchema": {"type": "object"}
                }
            ]
        });

        let listed = capability_list(response.clone()).unwrap();
        assert_eq!(listed["revision"], 7);
        assert_eq!(listed["result"][0]["id"], "editor.get_state");
        assert!(listed["result"][0].get("inputSchema").is_none());
        assert!(listed["result"][0].get("resultSchema").is_none());
        assert_eq!(listed["result"][1]["affectedMode"], "advanced");

        let selected =
            selected_capabilities(response, &["layer.add_animation".to_owned()]).unwrap();
        assert_eq!(selected["result"].as_array().unwrap().len(), 1);
        assert_eq!(selected["result"][0]["id"], "layer.add_animation");
        assert_eq!(selected["result"][0]["inputSchema"]["type"], "object");
    }

    #[test]
    fn state_summary_omits_large_content_and_reports_measured_layer_facts() {
        let response = json!({
            "ok": true,
            "requestId": "request-2",
            "revision": 11,
            "result": {
                "contractDigest": "digest",
                "revision": 11,
                "revisionEpoch": "epoch",
                "mode": "advanced",
                "readiness": {
                    "projectHydrated": true,
                    "sourceReady": false,
                    "projectReady": true,
                    "mediaValidationPending": false
                },
                "basic": {},
                "advanced": {
                    "personCutoutReadiness": [],
                    "scene": {
                        "version": 1,
                        "canvas": {"width": 1280, "height": 720},
                        "timeline": {"duration": 30, "workArea": {"start": 0, "end": 30}},
                        "layers": [
                            {
                                "id": "animation-1",
                                "type": "animation",
                                "name": "Motion",
                                "visible": true,
                                "locked": false,
                                "start": 0,
                                "end": 30,
                                "x": 0,
                                "y": 0,
                                "width": 100,
                                "height": 100,
                                "rotation": 0,
                                "opacity": 1,
                                "html": "<canvas></canvas>",
                                "css": "canvas{}",
                                "javascript": "window.gifgunAnimation.register({});"
                            },
                            {
                                "id": "caption-1",
                                "type": "caption",
                                "name": "Captions",
                                "visible": true,
                                "locked": false,
                                "start": 0,
                                "end": 30,
                                "x": 0,
                                "y": 80,
                                "width": 100,
                                "height": 10,
                                "rotation": 0,
                                "opacity": 1,
                                "cues": [
                                    {"id": "cue-1", "start": 0, "end": 1, "text": "Private text"}
                                ],
                                "style": {}
                            }
                        ]
                    }
                },
                "export": {"settings": {"selectedOutputType": "mp4"}, "paletteMode": null},
                "preview": {"currentTime": 0, "playing": false},
                "render": {"status": "idle", "progress": 0},
                "history": {"canUndo": false}
            }
        });

        let summary = state_summary(response).unwrap();
        assert_eq!(summary["result"]["revision"], 11);
        let layers = summary["result"]["advanced"]["scene"]["layers"]
            .as_array()
            .unwrap();
        assert_eq!(layers[0]["sourceBytes"]["html"], 17);
        assert!(layers[0].get("html").is_none());
        assert!(layers[0].get("javascript").is_none());
        assert_eq!(layers[1]["cueCount"], 1);
        assert!(layers[1].get("cues").is_none());
    }
}
