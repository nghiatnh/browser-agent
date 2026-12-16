//! Stdio MCP server: newline-delimited JSON-RPC 2.0 with a responsive reader
//! loop and a sequential tool worker that lazily owns a browser session.

pub mod protocol;
pub mod session;
pub mod tools;

use anyhow::Result;
use serde_json::{json, Value};
use std::path::PathBuf;
use tokio::io::{AsyncBufRead, AsyncBufReadExt, AsyncWrite, AsyncWriteExt};
use tokio::sync::mpsc;
use tracing::{debug, info};

use crate::config::McpConfig;
use protocol::{error_response, initialize_result, ok_response, parse_line, IncomingMessage};
use session::McpSession;
use tools::{tool_definitions, ToolExecutor};

struct ToolCall {
    id: Value,
    name: String,
    arguments: Value,
}

/// Serve MCP on any pair of async streams; stdout lines are written by one task
/// so a slow tool call never blocks answers to `ping` or `tools/list`.
pub async fn serve<E, R, W>(mut executor: E, reader: R, writer: W) -> Result<()>
where
    E: ToolExecutor + 'static,
    R: AsyncBufRead + Unpin + Send + 'static,
    W: AsyncWrite + Unpin + Send + 'static,
{
    let (out_tx, mut out_rx) = mpsc::channel::<Value>(32);
    let writer_task = tokio::spawn(async move {
        let mut writer = writer;
        while let Some(message) = out_rx.recv().await {
            let mut line = serde_json::to_string(&message)?;
            line.push('\n');
            writer.write_all(line.as_bytes()).await?;
            writer.flush().await?;
        }
        Ok::<(), anyhow::Error>(())
    });

    let (call_tx, mut call_rx) = mpsc::channel::<ToolCall>(8);
    let worker_out = out_tx.clone();
    let worker = tokio::spawn(async move {
        while let Some(call) = call_rx.recv().await {
            let outcome = executor.call_tool(&call.name, call.arguments).await;
            let response = ok_response(call.id, outcome.into_result());
            if worker_out.send(response).await.is_err() {
                break;
            }
        }
    });

    let mut lines = reader.lines();
    while let Some(line) = lines.next_line().await? {
        if line.trim().is_empty() {
            continue;
        }
        match parse_line(&line) {
            IncomingMessage::Invalid(response) => {
                let _ = out_tx.send(response).await;
            }
            IncomingMessage::Notification { method, .. } => {
                if method == "notifications/cancelled" {
                    debug!("client cancelled a request");
                }
            }
            IncomingMessage::Request { id, method, params } => match method.as_str() {
                "initialize" => {
                    let requested = params
                        .get("protocolVersion")
                        .and_then(Value::as_str);
                    let _ = out_tx
                        .send(ok_response(id, initialize_result(requested)))
                        .await;
                }
                "ping" => {
                    let _ = out_tx.send(ok_response(id, json!({}))).await;
                }
                "tools/list" => {
                    let _ = out_tx
                        .send(ok_response(id, json!({ "tools": tool_definitions() })))
                        .await;
                }
                "tools/call" => match decode_call_params(&params) {
                    Ok((name, arguments)) => {
                        let response_id = id.clone();
                        if call_tx
                            .send(ToolCall {
                                id,
                                name,
                                arguments,
                            })
                            .await
                            .is_err()
                        {
                            let _ = out_tx
                                .send(error_response(
                                    response_id,
                                    -32603,
                                    "tool worker stopped",
                                ))
                                .await;
                        }
                    }
                    Err(message) => {
                        let _ = out_tx.send(error_response(id, -32602, &message)).await;
                    }
                },
                other => {
                    let _ = out_tx
                        .send(error_response(
                            id,
                            -32601,
                            &format!("Method not found: {other}"),
                        ))
                        .await;
                }
            },
        }
    }

    worker.abort();
    let _ = worker.await;
    drop(call_tx);
    drop(out_tx);
    writer_task.await??;
    Ok(())
}

fn decode_call_params(params: &Value) -> std::result::Result<(String, Value), String> {
    let object = params
        .as_object()
        .ok_or_else(|| "tools/call params must be an object".to_string())?;
    let name = object
        .get("name")
        .and_then(Value::as_str)
        .ok_or_else(|| "tools/call requires a string name".to_string())?
        .to_string();
    let arguments = match object.get("arguments") {
        None | Some(Value::Null) => json!({}),
        Some(Value::Object(map)) => Value::Object(map.clone()),
        Some(_) => return Err("tools/call arguments must be an object".to_string()),
    };
    Ok((name, arguments))
}

/// Run the MCP server on stdin/stdout with the default browser session.
pub async fn serve_stdin(cfg: McpConfig, socket_dir: PathBuf) -> Result<()> {
    info!(
        session = %cfg.browser.session,
        "starting MCP stdio server"
    );
    let session = McpSession::new(cfg, socket_dir);
    let reader = tokio::io::BufReader::new(tokio::io::stdin());
    let writer = tokio::io::stdout();
    serve(session, reader, writer).await
}

#[cfg(test)]
mod tests {
    use super::serve;
    use super::tools::{ToolExecutor, ToolOutcome};
    use serde_json::{json, Value};
    use std::sync::Arc;
    use std::time::Duration;
    use tokio::io::{AsyncBufReadExt, AsyncWriteExt, BufReader, Lines, ReadHalf, WriteHalf};
    use tokio::sync::Notify;

    struct FakeExecutor;

    #[async_trait::async_trait]
    impl ToolExecutor for FakeExecutor {
        async fn call_tool(&mut self, name: &str, args: Value) -> ToolOutcome {
            ToolOutcome::text(format!("tool {name} x={}", args["x"]))
        }
    }

    struct BlockingExecutor {
        started: Arc<Notify>,
        release: Arc<Notify>,
    }

    #[async_trait::async_trait]
    impl ToolExecutor for BlockingExecutor {
        async fn call_tool(&mut self, _name: &str, _args: Value) -> ToolOutcome {
            self.started.notify_one();
            self.release.notified().await;
            ToolOutcome::text("slow done")
        }
    }

    type ClientWriter = WriteHalf<tokio::io::DuplexStream>;
    type ClientLines = Lines<BufReader<ReadHalf<tokio::io::DuplexStream>>>;

    async fn spawn_server<E: ToolExecutor + 'static>(
        executor: E,
    ) -> (
        ClientWriter,
        ClientLines,
        tokio::task::JoinHandle<anyhow::Result<()>>,
    ) {
        let (client, server) = tokio::io::duplex(65536);
        let (server_r, server_w) = tokio::io::split(server);
        let (client_r, client_w) = tokio::io::split(client);
        let task = tokio::spawn(serve(executor, BufReader::new(server_r), server_w));
        (client_w, BufReader::new(client_r).lines(), task)
    }

    async fn send(writer: &mut ClientWriter, value: Value) {
        writer
            .write_all((serde_json::to_string(&value).unwrap() + "\n").as_bytes())
            .await
            .unwrap();
        writer.flush().await.unwrap();
    }

    async fn next(reader: &mut ClientLines) -> Value {
        let line = tokio::time::timeout(Duration::from_secs(2), reader.next_line())
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        serde_json::from_str(&line).unwrap()
    }

    #[tokio::test]
    async fn mcp_session_handles_initialize_list_ping_and_tool_call() {
        let (mut writer, mut reader, task) = spawn_server(FakeExecutor).await;
        send(
            &mut writer,
            json!({"jsonrpc":"2.0","id":1,"method":"initialize","params":{"protocolVersion":"2025-06-18","capabilities":{},"clientInfo":{"name":"test","version":"0"}}}),
        )
        .await;
        let init = next(&mut reader).await;
        assert_eq!(init["id"], 1);
        assert_eq!(init["result"]["serverInfo"]["name"], "browser-agent");
        assert_eq!(init["result"]["protocolVersion"], "2025-06-18");

        send(
            &mut writer,
            json!({"jsonrpc":"2.0","method":"notifications/initialized","params":{}}),
        )
        .await;
        send(
            &mut writer,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/list","params":{}}),
        )
        .await;
        let list = next(&mut reader).await;
        assert_eq!(list["id"], 2);
        assert_eq!(list["result"]["tools"].as_array().unwrap().len(), 18);

        send(
            &mut writer,
            json!({"jsonrpc":"2.0","id":3,"method":"ping","params":{}}),
        )
        .await;
        let ping = next(&mut reader).await;
        assert_eq!(ping["id"], 3);
        assert_eq!(ping["result"], json!({}));

        send(
            &mut writer,
            json!({"jsonrpc":"2.0","id":4,"method":"tools/call","params":{"name":"browser_click","arguments":{"x":7}}}),
        )
        .await;
        let call = next(&mut reader).await;
        assert_eq!(call["id"], 4);
        assert_eq!(
            call["result"]["content"][0]["text"],
            "tool browser_click x=7"
        );
        assert!(call["result"].get("isError").is_none());

        drop(writer);
        drop(reader);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn unknown_method_and_invalid_json_do_not_kill_the_server() {
        let (mut writer, mut reader, task) = spawn_server(FakeExecutor).await;
        writer.write_all(b"not json\n").await.unwrap();
        writer.flush().await.unwrap();
        let bad = next(&mut reader).await;
        assert_eq!(bad["id"], Value::Null);
        assert_eq!(bad["error"]["code"], -32700);

        send(
            &mut writer,
            json!({"jsonrpc":"2.0","id":2,"method":"no/such","params":{}}),
        )
        .await;
        let unknown = next(&mut reader).await;
        assert_eq!(unknown["error"]["code"], -32601);

        send(
            &mut writer,
            json!({"jsonrpc":"2.0","id":3,"method":"ping","params":{}}),
        )
        .await;
        let ping = next(&mut reader).await;
        assert_eq!(ping["id"], 3);
        assert_eq!(ping["result"], json!({}));
        drop(writer);
        drop(reader);
        task.await.unwrap().unwrap();
    }

    #[tokio::test]
    async fn ping_is_answered_while_a_slow_tool_call_runs() {
        let started = Arc::new(Notify::new());
        let release = Arc::new(Notify::new());
        let (mut writer, mut reader, task) = spawn_server(BlockingExecutor {
            started: Arc::clone(&started),
            release: Arc::clone(&release),
        })
        .await;
        send(
            &mut writer,
            json!({"jsonrpc":"2.0","id":2,"method":"tools/call","params":{"name":"browser_wait_for","arguments":{}}}),
        )
        .await;
        tokio::time::timeout(Duration::from_secs(1), started.notified())
            .await
            .unwrap();

        send(
            &mut writer,
            json!({"jsonrpc":"2.0","id":3,"method":"ping","params":{}}),
        )
        .await;
        let ping = tokio::time::timeout(Duration::from_millis(500), next(&mut reader))
            .await
            .expect("ping must be answered while the tool call runs");
        assert_eq!(ping["id"], 3);
        assert_eq!(ping["result"], json!({}));

        release.notify_one();
        let slow = next(&mut reader).await;
        assert_eq!(slow["id"], 2);
        assert_eq!(slow["result"]["content"][0]["text"], "slow done");
        drop(writer);
        drop(reader);
        task.await.unwrap().unwrap();
    }
}
