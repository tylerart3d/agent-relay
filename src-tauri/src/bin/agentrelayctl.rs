use std::{env, io::Read, process::ExitCode, time::Duration};

use reqwest::{Client, Method, StatusCode};
use serde_json::{json, Map, Value};

const DEFAULT_ENDPOINT: &str = "http://127.0.0.1:38475";
const REQUEST_TIMEOUT: Duration = Duration::from_secs(10 * 60);

#[derive(Debug, PartialEq)]
struct Cli {
    endpoint: String,
    pretty: bool,
    command: Command,
}

#[derive(Debug, PartialEq)]
enum Command {
    Manage(Value),
    Status,
    Health,
    Models {
        host: Option<String>,
        running: bool,
    },
    Load {
        host: String,
        model: String,
        force: bool,
    },
    Unload {
        host: String,
        force: bool,
    },
    UnloadAll {
        force: bool,
    },
    Chat {
        model: String,
        prompt: PromptSource,
        max_tokens: u32,
    },
    LastRequest {
        client: String,
    },
    Mcp {
        client: Option<String>,
    },
    Version,
    Help,
}

#[derive(Debug, PartialEq)]
enum PromptSource {
    Argument(String),
    Stdin,
}

#[tokio::main]
async fn main() -> ExitCode {
    let cli = match parse_args(env::args().skip(1).collect()) {
        Ok(cli) => cli,
        Err(error) => {
            print_error("usage", &error, false);
            eprintln!("\n{}", usage());
            return ExitCode::from(2);
        }
    };

    if cli.command == Command::Help {
        println!("{}", usage());
        return ExitCode::SUCCESS;
    }
    if cli.command == Command::Version {
        print_json(
            &json!({"ok": true, "version": env!("CARGO_PKG_VERSION")}),
            cli.pretty,
        );
        return ExitCode::SUCCESS;
    }

    let client = match Client::builder().timeout(REQUEST_TIMEOUT).build() {
        Ok(client) => client,
        Err(error) => {
            print_error("client", &error.to_string(), cli.pretty);
            return ExitCode::FAILURE;
        }
    };
    if let Command::Mcp {
        client: default_client,
    } = &cli.command
    {
        return match mcp::serve(&client, &cli.endpoint, default_client.as_deref()).await {
            Ok(()) => ExitCode::SUCCESS,
            Err(error) => {
                eprintln!("agentrelayctl mcp: {error}");
                ExitCode::FAILURE
            }
        };
    }
    match execute(&client, &cli).await {
        Ok((value, code)) => {
            print_json(&value, cli.pretty);
            ExitCode::from(code)
        }
        Err(error) => {
            print_error("connection", &error, cli.pretty);
            ExitCode::from(3)
        }
    }
}

async fn execute(client: &Client, cli: &Cli) -> Result<(Value, u8), String> {
    match &cli.command {
        Command::Manage(body) => {
            let (status, body) = request_json(
                client,
                Method::POST,
                &endpoint(&cli.endpoint, "/api/v1/manage"),
                Some(body.clone()),
            )
            .await?;
            Ok(response_envelope(status, "result", body))
        }
        Command::Status => {
            let (status, body) = request_json(
                client,
                Method::GET,
                &endpoint(&cli.endpoint, "/api/v1/status"),
                None,
            )
            .await?;
            Ok(response_envelope(status, "status", body))
        }
        Command::Health => health(client, &cli.endpoint).await,
        Command::Models { host, running } => {
            models(client, &cli.endpoint, host.as_deref(), *running).await
        }
        Command::Load { host, model, force } => {
            control(
                client,
                &cli.endpoint,
                "load",
                json!({"host_id": host, "model_id": model, "force": force}),
            )
            .await
        }
        Command::Unload { host, force } => {
            control(
                client,
                &cli.endpoint,
                "unload",
                json!({"host_id": host, "force": force}),
            )
            .await
        }
        Command::UnloadAll { force } => unload_all(client, &cli.endpoint, *force).await,
        Command::Chat {
            model,
            prompt,
            max_tokens,
        } => chat(client, &cli.endpoint, model, prompt, *max_tokens).await,
        Command::LastRequest { client: name } => {
            let (status, body) = request_json(
                client,
                Method::GET,
                &endpoint(&cli.endpoint, &mcp::last_request_path(name)),
                None,
            )
            .await?;
            Ok(response_envelope(status, "last_request", body))
        }
        Command::Version | Command::Help | Command::Mcp { .. } => unreachable!(),
    }
}

async fn health(client: &Client, base: &str) -> Result<(Value, u8), String> {
    let (status, body) =
        request_json(client, Method::GET, &endpoint(base, "/api/v1/status"), None).await?;
    if !status.is_success() {
        return Ok(response_envelope(status, "status", body));
    }
    let hosts = body
        .get("hosts")
        .and_then(Value::as_array)
        .cloned()
        .unwrap_or_default();
    let online_hosts = hosts
        .iter()
        .filter(|host| host.get("connection").and_then(Value::as_str) != Some("offline"))
        .count();
    Ok((
        json!({
            "ok": true,
            "endpoint": base,
            "local_host_id": body.get("local_host_id"),
            "online_hosts": online_hosts,
            "host_count": hosts.len(),
            "refreshed_at_ms": body.get("refreshed_at_ms")
        }),
        0,
    ))
}

async fn models(
    client: &Client,
    base: &str,
    host_filter: Option<&str>,
    running_only: bool,
) -> Result<(Value, u8), String> {
    let (status, body) =
        request_json(client, Method::GET, &endpoint(base, "/api/v1/status"), None).await?;
    if !status.is_success() {
        return Ok(response_envelope(status, "status", body));
    }

    let mut output = Vec::new();
    for host in body
        .get("hosts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
    {
        let host_id = host.get("id").and_then(Value::as_str).unwrap_or_default();
        if host_filter.is_some_and(|filter| filter != host_id) {
            continue;
        }
        let loaded = host.get("loaded_model_id").and_then(Value::as_str);
        for profile in host
            .get("models")
            .and_then(Value::as_array)
            .into_iter()
            .flatten()
        {
            let profile_id = profile
                .get("id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let is_loaded = loaded == Some(profile_id);
            if running_only && !is_loaded {
                continue;
            }
            let mut entry = profile.as_object().cloned().unwrap_or_else(Map::new);
            entry.insert("host_id".into(), Value::String(host_id.to_owned()));
            entry.insert(
                "host_display_name".into(),
                host.get("display_name").cloned().unwrap_or(Value::Null),
            );
            entry.insert(
                "connection".into(),
                host.get("connection").cloned().unwrap_or(Value::Null),
            );
            entry.insert("loaded".into(), Value::Bool(is_loaded));
            entry.insert(
                "active_requests".into(),
                host.get("active_requests").cloned().unwrap_or(json!(0)),
            );
            entry.insert(
                "tokens_per_second".into(),
                host.get("tokens_per_second")
                    .cloned()
                    .unwrap_or(Value::Null),
            );
            output.push(Value::Object(entry));
        }
    }

    if host_filter.is_some() && output.is_empty() {
        let known_host = body
            .get("hosts")
            .and_then(Value::as_array)
            .is_some_and(|hosts| {
                hosts
                    .iter()
                    .any(|host| host.get("id").and_then(Value::as_str) == host_filter)
            });
        if !known_host {
            return Ok((
                json!({"ok": false, "error": {"kind": "unknown_host", "message": format!("unknown fleet host: {}", host_filter.unwrap_or_default())}}),
                5,
            ));
        }
    }

    Ok((json!({"ok": true, "models": output}), 0))
}

async fn control(
    client: &Client,
    base: &str,
    action: &str,
    payload: Value,
) -> Result<(Value, u8), String> {
    let (status, body) = request_json(
        client,
        Method::POST,
        &endpoint(base, &format!("/api/v1/control/{action}")),
        Some(payload),
    )
    .await?;
    Ok(response_envelope(status, "result", body))
}

async fn unload_all(client: &Client, base: &str, force: bool) -> Result<(Value, u8), String> {
    let (status, snapshot) =
        request_json(client, Method::GET, &endpoint(base, "/api/v1/status"), None).await?;
    if !status.is_success() {
        return Ok(response_envelope(status, "status", snapshot));
    }

    let host_ids: Vec<String> = snapshot
        .get("hosts")
        .and_then(Value::as_array)
        .into_iter()
        .flatten()
        .filter(|host| host.get("connection").and_then(Value::as_str) != Some("offline"))
        .filter(|host| {
            host.get("loaded_model_id")
                .is_some_and(|model| !model.is_null())
        })
        .filter_map(|host| host.get("id").and_then(Value::as_str).map(str::to_owned))
        .collect();

    let mut results = Vec::new();
    let mut failed = false;
    for host_id in host_ids {
        let (status, body) = request_json(
            client,
            Method::POST,
            &endpoint(base, "/api/v1/control/unload"),
            Some(json!({"host_id": host_id, "force": force})),
        )
        .await?;
        failed |= !status.is_success();
        results.push(json!({
            "host_id": host_id,
            "status": status.as_u16(),
            "ok": status.is_success(),
            "result": body
        }));
    }

    Ok((json!({"ok": !failed, "results": results}), u8::from(failed)))
}

async fn chat(
    client: &Client,
    base: &str,
    model: &str,
    prompt: &PromptSource,
    max_tokens: u32,
) -> Result<(Value, u8), String> {
    let prompt = match prompt {
        PromptSource::Argument(prompt) => prompt.clone(),
        PromptSource::Stdin => {
            let mut prompt = String::new();
            std::io::stdin()
                .read_to_string(&mut prompt)
                .map_err(|error| format!("failed to read prompt from stdin: {error}"))?;
            if prompt.trim().is_empty() {
                return Ok((
                    json!({"ok": false, "error": {"kind": "empty_prompt", "message": "stdin contained no prompt"}}),
                    2,
                ));
            }
            prompt
        }
    };
    let payload = json!({
        "model": model,
        "messages": [{"role": "user", "content": prompt}],
        "max_tokens": max_tokens,
        "stream": false
    });
    let (status, body) = request_json(
        client,
        Method::POST,
        &endpoint(base, "/v1/chat/completions"),
        Some(payload),
    )
    .await?;
    Ok(response_envelope(status, "response", body))
}

async fn request_json(
    client: &Client,
    method: Method,
    url: &str,
    body: Option<Value>,
) -> Result<(StatusCode, Value), String> {
    let mut request = client.request(method, url);
    if let Some(body) = body {
        request = request.json(&body);
    }
    let response = request
        .send()
        .await
        .map_err(|error| format!("failed to contact Agent Relay at {url}: {error}"))?;
    let status = response.status();
    let bytes = response
        .bytes()
        .await
        .map_err(|error| format!("failed to read Agent Relay response: {error}"))?;
    let body = serde_json::from_slice(&bytes)
        .unwrap_or_else(|_| json!({"error": String::from_utf8_lossy(&bytes).trim().to_owned()}));
    Ok((status, body))
}

fn response_envelope(status: StatusCode, key: &str, body: Value) -> (Value, u8) {
    if status.is_success() {
        let mut response = Map::new();
        response.insert("ok".into(), Value::Bool(true));
        response.insert(key.into(), body);
        (Value::Object(response), 0)
    } else {
        let message = body
            .get("error")
            .and_then(Value::as_str)
            .unwrap_or_else(|| {
                status
                    .canonical_reason()
                    .unwrap_or("Agent Relay request failed")
            });
        (
            json!({
                "ok": false,
                "status": status.as_u16(),
                "error": {"kind": error_kind(status), "message": message},
                "response": body
            }),
            exit_code(status),
        )
    }
}

fn error_kind(status: StatusCode) -> &'static str {
    match status {
        StatusCode::CONFLICT => "conflict",
        StatusCode::NOT_FOUND => "not_found",
        StatusCode::SERVICE_UNAVAILABLE => "unavailable",
        _ if status.is_client_error() => "invalid_request",
        _ => "server_error",
    }
}

fn exit_code(status: StatusCode) -> u8 {
    match status {
        StatusCode::CONFLICT => 4,
        StatusCode::NOT_FOUND => 5,
        StatusCode::SERVICE_UNAVAILABLE => 6,
        _ => 1,
    }
}

fn endpoint(base: &str, path: &str) -> String {
    format!("{}{}", base.trim_end_matches('/'), path)
}

fn print_json(value: &Value, pretty: bool) {
    let output = if pretty {
        serde_json::to_string_pretty(value)
    } else {
        serde_json::to_string(value)
    }
    .expect("JSON output must serialize");
    println!("{output}");
}

fn print_error(kind: &str, message: &str, pretty: bool) {
    let value = json!({"ok": false, "error": {"kind": kind, "message": message}});
    let output = if pretty {
        serde_json::to_string_pretty(&value)
    } else {
        serde_json::to_string(&value)
    }
    .expect("JSON error must serialize");
    eprintln!("{output}");
}

fn parse_args(args: Vec<String>) -> Result<Cli, String> {
    let mut endpoint = env::var("AGENTRELAY_ENDPOINT").unwrap_or_else(|_| DEFAULT_ENDPOINT.into());
    let mut pretty = false;
    let mut position = 0;
    while position < args.len() {
        match args[position].as_str() {
            "--endpoint" => {
                position += 1;
                endpoint = args
                    .get(position)
                    .cloned()
                    .ok_or_else(|| "--endpoint requires a URL".to_owned())?;
                position += 1;
            }
            "--pretty" => {
                pretty = true;
                position += 1;
            }
            _ => break,
        }
    }

    let command_name = args.get(position).map(String::as_str).unwrap_or("help");
    position += usize::from(position < args.len());
    let command_args = &args[position..];
    let command = match command_name {
        "settings" | "harnesses" | "configure" | "route" | "disconnect" | "reload"
        | "inference" | "launch" | "service" => parse_manage(command_name, command_args)?,
        "status" => no_args(command_args, Command::Status)?,
        "health" => no_args(command_args, Command::Health)?,
        "models" => parse_models(command_args)?,
        "load" => parse_load(command_args)?,
        "unload" => parse_unload(command_args)?,
        "unload-all" => Command::UnloadAll {
            force: parse_force_only(command_args)?,
        },
        "chat" => parse_chat(command_args)?,
        "last-request" => match command_args {
            [client] => Command::LastRequest {
                client: client.clone(),
            },
            _ => return Err("last-request requires one client name".into()),
        },
        "mcp" => match command_args {
            [] => Command::Mcp { client: None },
            [flag, client] if flag == "--client" => Command::Mcp {
                client: Some(client.clone()),
            },
            _ => return Err("usage: mcp [--client NAME]".into()),
        },
        "version" | "--version" | "-V" => no_args(command_args, Command::Version)?,
        "help" | "--help" | "-h" => Command::Help,
        other => return Err(format!("unknown command: {other}")),
    };
    Ok(Cli {
        endpoint,
        pretty,
        command,
    })
}

fn no_args(args: &[String], command: Command) -> Result<Command, String> {
    if args.is_empty() {
        Ok(command)
    } else {
        Err(format!("unexpected argument: {}", args[0]))
    }
}

fn parse_manage(action: &str, args: &[String]) -> Result<Command, String> {
    let fields: &[&str] = match action {
        "settings" => &[],
        "harnesses" => &["host"],
        "configure" => &["host", "harness"],
        "route" | "reload" => &["client", "model"],
        "disconnect" => &["client"],
        "inference" => &["client"],
        "launch" => &["client"],
        "service" => &["operation"],
        _ => return Err("unknown management command".into()),
    };
    let mut body = json!({"action":action});
    for (index, field) in fields.iter().enumerate() {
        let arg = args
            .get(index)
            .filter(|v| !v.starts_with("--"))
            .ok_or_else(|| format!("{action} requires {field}"))?;
        body[*field] = json!(arg);
    }
    let mut i = fields.len();
    while i < args.len() {
        let flag = args[i].as_str();
        let key = match (action, flag) {
            ("reload" | "service", "--force") => {
                body["force"] = json!(true);
                i += 1;
                continue;
            }
            ("inference", "--reset") => {
                body["reset"] = json!(true);
                i += 1;
                continue;
            }
            ("launch", "--directory") => "directory",
            ("inference", "--thinking") => "effort",
            _ => return Err(format!("unexpected {action} argument: {flag}")),
        };
        i += 1;
        let arg = args
            .get(i)
            .ok_or_else(|| format!("{flag} requires a value"))?;
        if body.get(key).is_some() {
            return Err(format!("duplicate option: {flag}"));
        }
        body[key] = json!(arg);
        i += 1;
    }
    if action == "launch" && body.get("directory").is_none() {
        return Err("launch requires --directory PATH".into());
    }
    if action == "inference" && body.as_object().unwrap().len() == 2 {
        return Err("inference requires a control option or --reset".into());
    }
    if body.get("reset") == Some(&json!(true)) && body.as_object().unwrap().len() > 3 {
        return Err("--reset cannot be combined with values".into());
    }
    Ok(Command::Manage(body))
}

fn parse_models(args: &[String]) -> Result<Command, String> {
    let mut host = None;
    let mut running = false;
    let mut position = 0;
    while position < args.len() {
        match args[position].as_str() {
            "--host" => {
                position += 1;
                host = Some(
                    args.get(position)
                        .cloned()
                        .ok_or_else(|| "--host requires a host ID".to_owned())?,
                );
            }
            "--running" => running = true,
            other => return Err(format!("unexpected models argument: {other}")),
        }
        position += 1;
    }
    Ok(Command::Models { host, running })
}

fn parse_load(args: &[String]) -> Result<Command, String> {
    let first = args
        .first()
        .ok_or_else(|| "load requires <host>/<model> or <host> <model>".to_owned())?;
    let (host, model, mut position) = if let Some((host, model)) = split_target(first) {
        (host, model, 1)
    } else {
        let model = args
            .get(1)
            .cloned()
            .ok_or_else(|| "load requires a model ID".to_owned())?;
        (first.clone(), model, 2)
    };
    let mut force = false;
    while position < args.len() {
        match args[position].as_str() {
            "--force" => force = true,
            other => return Err(format!("unexpected load argument: {other}")),
        }
        position += 1;
    }
    Ok(Command::Load { host, model, force })
}

fn parse_unload(args: &[String]) -> Result<Command, String> {
    let host = args
        .first()
        .cloned()
        .ok_or_else(|| "unload requires a host ID".to_owned())?;
    let force = parse_force_only(&args[1..])?;
    Ok(Command::Unload { host, force })
}

fn parse_force_only(args: &[String]) -> Result<bool, String> {
    let mut force = false;
    for argument in args {
        if argument == "--force" && !force {
            force = true;
        } else {
            return Err(format!("unexpected argument: {argument}"));
        }
    }
    Ok(force)
}

fn parse_chat(args: &[String]) -> Result<Command, String> {
    let model = args
        .first()
        .cloned()
        .ok_or_else(|| "chat requires <host>/<model>".to_owned())?;
    if split_target(&model).is_none() {
        return Err("chat model must use <host>/<model>".into());
    }
    let mut prompt = None;
    let mut max_tokens = 512;
    let mut position = 1;
    while position < args.len() {
        match args[position].as_str() {
            "--prompt" => {
                position += 1;
                prompt = Some(PromptSource::Argument(
                    args.get(position)
                        .cloned()
                        .ok_or_else(|| "--prompt requires text".to_owned())?,
                ));
            }
            "--stdin" => prompt = Some(PromptSource::Stdin),
            "--max-tokens" => {
                position += 1;
                max_tokens = args
                    .get(position)
                    .ok_or_else(|| "--max-tokens requires a value".to_owned())?
                    .parse::<u32>()
                    .map_err(|_| "--max-tokens must be a positive integer".to_owned())?;
                if max_tokens == 0 {
                    return Err("--max-tokens must be greater than zero".into());
                }
            }
            other => return Err(format!("unexpected chat argument: {other}")),
        }
        position += 1;
    }
    let prompt = prompt.ok_or_else(|| "chat requires --prompt <text> or --stdin".to_owned())?;
    Ok(Command::Chat {
        model,
        prompt,
        max_tokens,
    })
}

fn split_target(target: &str) -> Option<(String, String)> {
    target
        .split_once('/')
        .filter(|(host, model)| !host.is_empty() && !model.is_empty())
        .map(|(host, model)| (host.to_owned(), model.to_owned()))
}

fn usage() -> &'static str {
    r#"agentrelayctl [--endpoint URL] [--pretty] <command>

Commands:
  health                                     Check the local control API
  status                                     Return the complete fleet snapshot
  models [--host ID] [--running]             List model profiles
  load <host>/<model> [--force]              Load a model on one host
  unload <host> [--force]                    Unload the model on one host
  unload-all [--force]                       Unload every loaded host
  chat <host>/<model> --prompt TEXT           Send a chat request
       [--max-tokens N]
  chat <host>/<model> --stdin                 Read a prompt from stdin
       [--max-tokens N]
  last-request <client>                      Model, route and speed of the
                                             client's last request
  mcp [--client NAME]                        Serve the agent_relay_model tool
                                             over MCP stdio for a harness
  version                                    Print the CLI version
  settings                                   Read saved controls
  harnesses <host>                           Inspect harness setup
  configure <host> <harness>                  Configure an installed harness
  route <client> <host>/<model>               Select a RUNNING model, no launch
  disconnect <hermes|opencode|openbot>                Clear a live route, keep model loaded
  reload <hermes|opencode|openbot> <host>/<model>      Restart the routed model
       [--force]                              Expected route must still match
  inference <client> --thinking LEVEL | --reset
                                     Thinking level when the harness sends none;
                                     mapped to each model's nearest level
  launch <client> --directory PATH           Launch CLI in an existing LOCAL folder
  service <start|stop|restart> [--force]      Control LOCAL llama-swap service

Clients: hermes, hermes_cli, opencode, opencode_cli, codex, claude_code,
pi, copilot, vscode, openbot (route only). Launch uses hermes/opencode for their CLI variants.
Configure uses open_code/open_code_cli (setup IDs). No availability overrides.

Output is compact JSON by default. Use --pretty for indented JSON.
Exit codes: 0 success, 1 server error, 2 usage, 3 connection, 4 conflict,
5 not found, 6 unavailable. AGENTRELAY_ENDPOINT overrides the default endpoint."#
}

mod mcp {
    //! Minimal MCP stdio server: one read-only tool that reports which model
    //! Agent Relay used for a client's last request and how fast it ran.
    use std::io::{BufRead, Write};

    use reqwest::{Client, Method};
    use serde_json::{json, Value};

    const PROTOCOL: &str = "2025-06-18";
    const TOOL: &str = "agent_relay_model";

    pub fn last_request_path(client: &str) -> String {
        format!("/api/v1/clients/{}/last-request", urlencode(client))
    }

    fn urlencode(value: &str) -> String {
        value
            .bytes()
            .map(|b| match b {
                b'a'..=b'z' | b'A'..=b'Z' | b'0'..=b'9' | b'_' | b'-' | b'.' => {
                    (b as char).to_string()
                }
                _ => format!("%{b:02X}"),
            })
            .collect()
    }

    pub async fn serve(
        client: &Client,
        base: &str,
        default_client: Option<&str>,
    ) -> Result<(), String> {
        let stdin = std::io::stdin();
        let mut stdout = std::io::stdout();
        for line in stdin.lock().lines() {
            let line = line.map_err(|error| error.to_string())?;
            if line.trim().is_empty() {
                continue;
            }
            let Some(reply) = handle(client, base, default_client, &line).await else {
                continue;
            };
            writeln!(stdout, "{reply}").map_err(|error| error.to_string())?;
            stdout.flush().map_err(|error| error.to_string())?;
        }
        Ok(())
    }

    /// One JSON-RPC message in, at most one reply out (notifications get none).
    pub async fn handle(
        client: &Client,
        base: &str,
        default_client: Option<&str>,
        line: &str,
    ) -> Option<Value> {
        let message: Value = match serde_json::from_str(line) {
            Ok(message) => message,
            Err(_) => return Some(error(Value::Null, -32700, "parse error")),
        };
        let id = message.get("id").cloned()?;
        let method = message.get("method").and_then(Value::as_str).unwrap_or("");
        Some(match method {
            "initialize" => result(
                id,
                json!({
                    "protocolVersion": message
                        .pointer("/params/protocolVersion")
                        .and_then(Value::as_str)
                        .unwrap_or(PROTOCOL),
                    "capabilities": {"tools": {}},
                    "serverInfo": {"name": "agent-relay", "version": env!("CARGO_PKG_VERSION")},
                }),
            ),
            "ping" => result(id, json!({})),
            "tools/list" => result(id, json!({"tools": [tool_definition(default_client)]})),
            "tools/call" => {
                if message.pointer("/params/name").and_then(Value::as_str) != Some(TOOL) {
                    return Some(error(id, -32602, "unknown tool"));
                }
                let requested = message
                    .pointer("/params/arguments/client")
                    .and_then(Value::as_str)
                    .filter(|c| !c.is_empty())
                    .or(default_client);
                result(id, call(client, base, requested).await)
            }
            _ => error(id, -32601, "method not found"),
        })
    }

    fn tool_definition(default_client: Option<&str>) -> Value {
        let about_client = match default_client {
            Some(name) => format!("Agent Relay client to report; defaults to \"{name}\"."),
            None => "Agent Relay client to report, for example openbot or hermes.".to_owned(),
        };
        json!({
            "name": TOOL,
            "title": "Agent Relay model",
            "description": "Which model Agent Relay used for this agent's last request, the route \
                (Auto list or pinned model), when it finished, and prefill and decode speed in \
                tokens per second. Read-only.",
            "inputSchema": {
                "type": "object",
                "properties": {"client": {"type": "string", "description": about_client}},
                "additionalProperties": false,
            },
            "annotations": {"readOnlyHint": true, "openWorldHint": false},
        })
    }

    async fn call(client: &Client, base: &str, requested: Option<&str>) -> Value {
        let Some(name) = requested else {
            return tool_error("No client given. Pass client, for example openbot or hermes.");
        };
        let url = format!("{}{}", base.trim_end_matches('/'), last_request_path(name));
        match super::request_json(client, Method::GET, &url, None).await {
            Ok((status, body)) if status.is_success() => json!({
                "content": [{"type": "text", "text": summary(&body)}],
                "structuredContent": body,
            }),
            Ok((_, body)) => tool_error(
                body.pointer("/error/message")
                    .and_then(Value::as_str)
                    .unwrap_or("Agent Relay refused the request"),
            ),
            Err(error) => tool_error(&format!("Agent Relay is not reachable: {error}")),
        }
    }

    pub fn summary(report: &Value) -> String {
        let client = report.get("client").and_then(Value::as_str).unwrap_or("?");
        let route = match report.pointer("/route/mode").and_then(Value::as_str) {
            Some("auto") => {
                let models: Vec<&str> = report
                    .pointer("/route/models")
                    .and_then(Value::as_array)
                    .map(|m| m.iter().filter_map(Value::as_str).collect())
                    .unwrap_or_default();
                format!("Auto route ({})", models.join(", "))
            }
            Some("pinned") => match report.pointer("/route/model").and_then(Value::as_str) {
                Some(model) => format!("pinned route ({model})"),
                None => "pinned route".to_owned(),
            },
            _ => "unknown route".to_owned(),
        };
        let Some(last) = report.get("last_request").filter(|l| !l.is_null()) else {
            return format!(
                "{client} is on the {route}. Agent Relay has no request from it since it started."
            );
        };
        let text = |key: &str| last.get(key).and_then(Value::as_str).unwrap_or("?");
        let number = |key: &str| last.get(key).and_then(Value::as_f64);
        let mut out = format!(
            "{client}'s last request was served by {} on the {route}, {} ago ({}).",
            text("model"),
            age(report
                .get("age_seconds")
                .and_then(Value::as_u64)
                .unwrap_or(0)),
            text("outcome"),
        );
        let speed = |v: Option<f64>| {
            v.map(|v| format!("{v:.1} tok/s"))
                .unwrap_or_else(|| "unknown".into())
        };
        if number("prefill_tokens_per_second").is_some()
            || number("decode_tokens_per_second").is_some()
        {
            out.push_str(&format!(
                " Prefill {}, decode {} ({}).",
                speed(number("prefill_tokens_per_second")),
                speed(number("decode_tokens_per_second")),
                match text("speed_source") {
                    "runtime" => "reported by the model server",
                    _ => "estimated by Relay, includes queueing and loading",
                },
            ));
        } else {
            out.push_str(" No speed was measured for it.");
        }
        if let Some(prompt) = number("prompt_tokens") {
            out.push_str(&format!(" Prompt {prompt:.0} tokens"));
            if let Some(cached) = number("cached_prompt_tokens").filter(|c| *c > 0.0) {
                out.push_str(&format!(" ({cached:.0} from cache)"));
            }
            if let Some(output) = number("output_tokens") {
                out.push_str(&format!(", output {output:.0}"));
            }
            out.push('.');
        }
        out
    }

    fn age(seconds: u64) -> String {
        match seconds {
            0..=59 => format!("{seconds} s"),
            60..=3599 => format!("{} min", seconds / 60),
            _ => format!("{:.1} h", seconds as f64 / 3600.0),
        }
    }

    fn tool_error(message: &str) -> Value {
        json!({"content": [{"type": "text", "text": message}], "isError": true})
    }

    fn result(id: Value, result: Value) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "result": result})
    }

    fn error(id: Value, code: i64, message: &str) -> Value {
        json!({"jsonrpc": "2.0", "id": id, "error": {"code": code, "message": message}})
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn parses_last_request_and_mcp_commands() {
        assert_eq!(
            parse_args(strings(&["last-request", "openbot"]))
                .unwrap()
                .command,
            Command::LastRequest {
                client: "openbot".into()
            }
        );
        assert_eq!(
            parse_args(strings(&["mcp"])).unwrap().command,
            Command::Mcp { client: None }
        );
        assert_eq!(
            parse_args(strings(&["mcp", "--client", "hermes"]))
                .unwrap()
                .command,
            Command::Mcp {
                client: Some("hermes".into())
            }
        );
        assert!(parse_args(strings(&["last-request"])).is_err());
        assert!(parse_args(strings(&["mcp", "--client"])).is_err());
        assert_eq!(
            mcp::last_request_path("a b/c"),
            "/api/v1/clients/a%20b%2Fc/last-request"
        );
    }

    #[tokio::test]
    async fn mcp_answers_handshake_and_lists_one_read_only_tool() {
        let client = Client::new();
        let base = "http://127.0.0.1:9";
        let init = mcp::handle(&client, base, Some("openbot"),
            r#"{"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-03-26"}}"#)
            .await.unwrap();
        assert_eq!(init["result"]["protocolVersion"], "2025-03-26");
        assert!(init["result"]["capabilities"]["tools"].is_object());
        assert!(mcp::handle(
            &client,
            base,
            None,
            r#"{"jsonrpc":"2.0","method":"notifications/initialized"}"#
        )
        .await
        .is_none());
        let list = mcp::handle(
            &client,
            base,
            Some("openbot"),
            r#"{"jsonrpc":"2.0","id":2,"method":"tools/list"}"#,
        )
        .await
        .unwrap();
        let tools = list["result"]["tools"].as_array().unwrap();
        assert_eq!(tools.len(), 1);
        assert_eq!(tools[0]["name"], "agent_relay_model");
        assert_eq!(tools[0]["annotations"]["readOnlyHint"], true);
        let unknown = mcp::handle(
            &client,
            base,
            None,
            r#"{"jsonrpc":"2.0","id":3,"method":"tools/call","params":{"name":"other"}}"#,
        )
        .await
        .unwrap();
        assert_eq!(unknown["error"]["code"], -32602);
        let no_client = mcp::handle(&client, base, None,
            r#"{"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"agent_relay_model","arguments":{}}}"#)
            .await.unwrap();
        assert_eq!(no_client["result"]["isError"], true);
        let offline = mcp::handle(&client, base, Some("openbot"),
            r#"{"jsonrpc":"2.0","id":5,"method":"tools/call","params":{"name":"agent_relay_model"}}"#)
            .await.unwrap();
        assert_eq!(offline["result"]["isError"], true);
        assert_eq!(
            mcp::handle(&client, base, None, "not json").await.unwrap()["error"]["code"],
            -32700
        );
    }

    #[test]
    fn mcp_summary_names_model_route_and_speeds() {
        let report = json!({
            "client": "openbot",
            "route": {"mode": "auto", "models": ["workstation/q4", "m1-pro/q4"]},
            "age_seconds": 125,
            "last_request": {
                "model": "workstation/q4", "outcome": "success",
                "prompt_tokens": 1200, "cached_prompt_tokens": 1000, "output_tokens": 85,
                "prefill_tokens_per_second": 512.3, "decode_tokens_per_second": 84.9,
                "speed_source": "runtime"
            }
        });
        assert_eq!(
            mcp::summary(&report),
            "openbot's last request was served by workstation/q4 on the Auto route \
             (workstation/q4, m1-pro/q4), 2 min ago (success). Prefill 512.3 tok/s, decode \
             84.9 tok/s (reported by the model server). Prompt 1200 tokens (1000 from cache), \
             output 85."
        );
        let idle = json!({"client": "hermes", "route": {"mode": "pinned", "model": null}, "last_request": null});
        assert_eq!(
            mcp::summary(&idle),
            "hermes is on the pinned route. Agent Relay has no request from it since it started."
        );
    }

    #[test]
    fn parses_all_management_commands() {
        for args in [
            vec!["settings"],
            vec!["harnesses", "mini"],
            vec!["configure", "mini", "pi"],
            vec!["route", "hermes", "mini/model"],
            vec!["disconnect", "hermes"],
            vec!["reload", "hermes", "mini/model", "--force"],
            vec!["inference", "opencode", "--thinking", "low"],
            vec!["inference", "opencode", "--reset"],
            vec!["launch", "pi", "--directory", "/tmp/project with spaces"],
            vec!["service", "restart", "--force"],
        ] {
            assert!(matches!(
                parse_args(strings(&args)).unwrap().command,
                Command::Manage(_)
            ));
        }
    }

    #[test]
    fn rejects_unsafe_or_incomplete_management_arguments() {
        for args in [
            vec!["availability", "mini"],
            vec!["launch", "pi"],
            vec!["reload", "hermes"],
            vec!["context", "hermes", "131072"],
            vec!["inference", "opencode", "--temperature", "0.3"],
            vec!["inference", "opencode", "--thinking-tokens", "1024"],
            vec!["inference", "opencode", "--reset", "--thinking", "low"],
            vec!["inference", "opencode"],
            vec!["service", "restart", "--host", "mini"],
        ] {
            assert!(parse_args(strings(&args)).is_err(), "{args:?}");
        }
    }

    #[tokio::test]
    async fn management_http_preserves_payload_and_conflict_exit_code() {
        use tokio::io::{AsyncReadExt, AsyncWriteExt};
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let server = tokio::spawn(async move {
            let (mut socket, _) = listener.accept().await.unwrap();
            let mut bytes = Vec::new();
            let mut chunk = [0; 4096];
            loop {
                let n = socket.read(&mut chunk).await.unwrap();
                assert!(n > 0);
                bytes.extend_from_slice(&chunk[..n]);
                if let Some(split) = bytes.windows(4).position(|v| v == b"\r\n\r\n") {
                    let headers = String::from_utf8_lossy(&bytes[..split]);
                    let length: usize = headers
                        .lines()
                        .find_map(|line| {
                            line.to_lowercase()
                                .strip_prefix("content-length:")
                                .map(|v| v.trim().parse().unwrap())
                        })
                        .unwrap();
                    if bytes.len() >= split + 4 + length {
                        assert!(headers.starts_with("POST /api/v1/manage "));
                        let body: Value =
                            serde_json::from_slice(&bytes[split + 4..split + 4 + length]).unwrap();
                        assert_eq!(
                            body,
                            json!({"action":"reload","client":"hermes","model":"mini/test"})
                        );
                        break;
                    }
                }
            }
            let body = r#"{"state":"conflict","message":"busy"}"#;
            socket.write_all(format!("HTTP/1.1 409 Conflict\r\nContent-Type: application/json\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len()).as_bytes()).await.unwrap();
        });
        let cli = parse_args(strings(&[
            "--endpoint",
            &format!("http://{address}"),
            "reload",
            "hermes",
            "mini/test",
        ]))
        .unwrap();
        let (reply, code) = execute(&Client::new(), &cli).await.unwrap();
        assert_eq!(code, 4);
        assert_eq!(reply["ok"], false);
        server.await.unwrap();
    }

    fn strings(values: &[&str]) -> Vec<String> {
        values.iter().map(|value| (*value).to_owned()).collect()
    }

    #[test]
    fn parses_qualified_load_with_force() {
        let cli = parse_args(strings(&[
            "--endpoint",
            "http://localhost:9000",
            "--pretty",
            "load",
            "workstation/qwen",
            "--force",
        ]))
        .expect("parse load");

        assert_eq!(cli.endpoint, "http://localhost:9000");
        assert!(cli.pretty);
        assert_eq!(
            cli.command,
            Command::Load {
                host: "workstation".into(),
                model: "qwen".into(),
                force: true
            }
        );
    }

    #[test]
    fn parses_separate_load_target() {
        let cli =
            parse_args(strings(&["load", "m1-pro", "ornith"])).expect("parse separate target");
        assert_eq!(
            cli.command,
            Command::Load {
                host: "m1-pro".into(),
                model: "ornith".into(),
                force: false
            }
        );
    }

    #[test]
    fn parses_filtered_model_list() {
        let cli = parse_args(strings(&["models", "--host", "air-m4", "--running"]))
            .expect("parse models");
        assert_eq!(
            cli.command,
            Command::Models {
                host: Some("air-m4".into()),
                running: true
            }
        );
    }

    #[test]
    fn chat_requires_an_explicit_prompt_source() {
        let error = parse_args(strings(&["chat", "workstation/qwen"]))
            .expect_err("missing prompt must fail");
        assert!(error.contains("--prompt"));
    }

    #[test]
    fn maps_control_statuses_to_stable_exit_codes() {
        assert_eq!(exit_code(StatusCode::CONFLICT), 4);
        assert_eq!(exit_code(StatusCode::NOT_FOUND), 5);
        assert_eq!(exit_code(StatusCode::SERVICE_UNAVAILABLE), 6);
        assert_eq!(exit_code(StatusCode::INTERNAL_SERVER_ERROR), 1);
    }
}
