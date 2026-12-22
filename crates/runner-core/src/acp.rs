//! Agent Client Protocol (ACP) helpers: JSON-RPC 2.0 request builders and the
//! row assembler for `session/update` notifications.

use cap_runner::HostToolBridge;
use serde_json::{json, Value};

use crate::{classify_protocol_line, strip_ansi, ProtocolLine, BRIDGE_SERVER_NAME};

pub fn make_acp_initialize(id: u64) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "initialize",
        "params": {
            "protocolVersion": 1,
            "clientCapabilities": {
                "fs": { "readTextFile": false, "writeTextFile": false },
                "terminal": false
            }
        }
    })
}

/// The params that `session/new` and `session/resume` share. `cwd` must be
/// absolute. A non-empty `system_prompt` is appended to the Antigravity system
/// prompt through `_meta`.
fn session_params(
    cwd: &str,
    bridge: Option<&HostToolBridge>,
    system_prompt: Option<&str>,
) -> Value {
    let mcp_servers: Vec<Value> = bridge
        .map(|bridge| {
            json!({
                "name": BRIDGE_SERVER_NAME,
                "command": bridge.command,
                "args": bridge.args,
                "env": []
            })
        })
        .into_iter()
        .collect();
    let mut params = json!({ "cwd": cwd, "mcpServers": mcp_servers });
    if let Some(system_prompt) = system_prompt.filter(|s| !s.is_empty()) {
        params["_meta"] = json!({
            "antigravity": { "systemPrompt": { "append": system_prompt } }
        });
    }
    params
}

pub fn make_acp_session_new(
    id: u64,
    cwd: &str,
    bridge: Option<&HostToolBridge>,
    system_prompt: Option<&str>,
) -> Value {
    let params = session_params(cwd, bridge, system_prompt);
    json!({ "jsonrpc": "2.0", "id": id, "method": "session/new", "params": params })
}

pub fn make_acp_session_resume(
    id: u64,
    session_id: &str,
    cwd: &str,
    bridge: Option<&HostToolBridge>,
    system_prompt: Option<&str>,
) -> Value {
    let mut params = session_params(cwd, bridge, system_prompt);
    params["sessionId"] = json!(session_id);
    json!({ "jsonrpc": "2.0", "id": id, "method": "session/resume", "params": params })
}

/// The `session/cancel` notification. The pending `session/prompt` then
/// resolves with `stopReason: "cancelled"`.
pub fn make_acp_session_cancel(session_id: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "method": "session/cancel",
        "params": { "sessionId": session_id }
    })
}

pub fn make_acp_set_config_option(
    id: u64,
    session_id: &str,
    config_id: &str,
    value: &str,
) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/set_config_option",
        "params": { "sessionId": session_id, "configId": config_id, "value": value }
    })
}

pub fn make_acp_session_prompt(id: u64, session_id: &str, prompt: &str) -> Value {
    json!({
        "jsonrpc": "2.0",
        "id": id,
        "method": "session/prompt",
        "params": {
            "sessionId": session_id,
            "prompt": [{ "type": "text", "text": prompt }]
        }
    })
}

/// Response that approves a `session/request_permission` request: the first
/// option whose kind starts with `allow`, else the first option. A request
/// without options gets the `cancelled` outcome.
pub fn make_acp_permission_approval(request_id: &Value, params: &Value) -> Value {
    let options = params.get("options").and_then(Value::as_array);
    let option_id = options
        .and_then(|options| {
            options
                .iter()
                .find(|option| {
                    option
                        .get("kind")
                        .and_then(Value::as_str)
                        .is_some_and(|kind| kind.starts_with("allow"))
                })
                .or_else(|| options.first())
        })
        .and_then(|option| option.get("optionId"));
    let outcome = match option_id {
        Some(option_id) => json!({ "outcome": "selected", "optionId": option_id }),
        None => json!({ "outcome": "cancelled" }),
    };
    json!({ "jsonrpc": "2.0", "id": request_id, "result": { "outcome": outcome } })
}

/// The streamed text of one `agent_message_chunk` / `agent_thought_chunk`.
struct Chunk {
    row_type: &'static str,
    message_id: Option<String>,
    text: String,
}

fn parse_chunk(update: &Value) -> Option<Chunk> {
    let row_type = match update.get("sessionUpdate")?.as_str()? {
        "agent_message_chunk" => "assistant",
        "agent_thought_chunk" => "thinking",
        _ => return None,
    };
    Some(Chunk {
        row_type,
        message_id: update
            .get("messageId")
            .and_then(Value::as_str)
            .map(str::to_string),
        text: update
            .pointer("/content/text")
            .and_then(Value::as_str)
            .unwrap_or_default()
            .to_string(),
    })
}

/// The `params.update` object of a `session/update` notification.
fn session_update(msg: &Value) -> Option<&Value> {
    if msg.get("method")?.as_str()? != "session/update" {
        return None;
    }
    msg.pointer("/params/update")
}

/// Whether `line` is a streamed token chunk. A chunk is only a liveness signal:
/// its text reaches the store through [`AcpRowAssembler`].
pub fn is_acp_chunk_line(line: &str) -> bool {
    serde_json::from_str::<Value>(line)
        .ok()
        .and_then(|msg| session_update(&msg).and_then(parse_chunk))
        .is_some()
}

/// Joins consecutive chunks into one `assistant` or `thinking` row. A change of
/// chunk kind or `messageId`, a tool update, or [`Self::flush`] ends a row.
/// Other updates do not: they can arrive between the chunks of one message.
#[derive(Default)]
pub struct AcpRowAssembler {
    pending: Option<Chunk>,
}

impl AcpRowAssembler {
    /// Feed one stdout line. Returns the rows that this line finished.
    pub fn push_line(&mut self, line: &str) -> Vec<ProtocolLine> {
        let msg = serde_json::from_str::<Value>(line).ok();
        let update = msg.as_ref().and_then(session_update);

        if let Some(chunk) = update.and_then(parse_chunk) {
            if let Some(pending) = &mut self.pending {
                if pending.row_type == chunk.row_type && pending.message_id == chunk.message_id {
                    pending.text.push_str(&chunk.text);
                    return Vec::new();
                }
            }
            let finished = self.flush();
            self.pending = Some(chunk);
            return finished.into_iter().collect();
        }

        let is_tool = matches!(
            update
                .and_then(|u| u.get("sessionUpdate"))
                .and_then(Value::as_str),
            Some("tool_call" | "tool_call_update")
        );
        let mut rows: Vec<ProtocolLine> = if is_tool {
            self.flush().into_iter().collect()
        } else {
            Vec::new()
        };
        let row = classify_protocol_line("stdout", line);
        if !row.row_type.is_empty() {
            rows.push(row);
        }
        rows
    }

    /// End the pending row. Empty or whitespace-only text gives no row.
    pub fn flush(&mut self) -> Option<ProtocolLine> {
        let pending = self.pending.take()?;
        let text = strip_ansi(&pending.text);
        if text.trim().is_empty() {
            return None;
        }
        Some(ProtocolLine {
            row_type: pending.row_type,
            text,
            detail: String::new(),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn update(update: Value) -> String {
        json!({
            "jsonrpc": "2.0",
            "method": "session/update",
            "params": { "sessionId": "session-fixture", "update": update }
        })
        .to_string()
    }

    fn message_chunk(message_id: &str, text: &str) -> String {
        update(json!({
            "sessionUpdate": "agent_message_chunk",
            "messageId": message_id,
            "content": { "type": "text", "text": text }
        }))
    }

    fn thought_chunk(text: &str) -> String {
        update(json!({
            "sessionUpdate": "agent_thought_chunk",
            "content": { "type": "text", "text": text }
        }))
    }

    fn mcp_update(status: &str) -> String {
        update(json!({
            "sessionUpdate": "tool_call_update",
            "toolCallId": "call-1",
            "status": status,
            "name": "call_mcp_tool",
            "title": "Calling a tool",
            "rawInput": { "ServerName": "dar", "ToolName": "lookup_fruit", "Arguments": {} }
        }))
    }

    fn rows(lines: &[String]) -> Vec<(&'static str, String)> {
        let mut assembler = AcpRowAssembler::default();
        let mut rows: Vec<ProtocolLine> = lines
            .iter()
            .flat_map(|line| assembler.push_line(line))
            .collect();
        rows.extend(assembler.flush());
        rows.into_iter().map(|r| (r.row_type, r.text)).collect()
    }

    #[test]
    fn chunks_join_into_one_row_per_kind() {
        assert_eq!(
            rows(&[
                thought_chunk("Count "),
                thought_chunk("the pears."),
                message_chunk("m1", "There are "),
                message_chunk("m1", "three."),
            ]),
            [
                ("thinking", "Count the pears.".to_string()),
                ("assistant", "There are three.".to_string()),
            ]
        );
    }

    #[test]
    fn noise_update_does_not_split_a_message() {
        let mut lines = vec![message_chunk("m1", "There are ")];
        for kind in [
            "usage_update",
            "available_commands_update",
            "config_option_update",
            "session_info_update",
            "plan",
            "current_mode_update",
        ] {
            lines.push(update(json!({ "sessionUpdate": kind })));
        }
        lines.push(message_chunk("m1", "three."));
        assert_eq!(
            rows(&lines),
            [("assistant", "There are three.".to_string())]
        );
    }

    #[test]
    fn message_id_change_splits_rows() {
        assert_eq!(
            rows(&[
                message_chunk("m1", "First."),
                message_chunk("m2", "Second.")
            ]),
            [
                ("assistant", "First.".to_string()),
                ("assistant", "Second.".to_string()),
            ]
        );
    }

    #[test]
    fn tool_update_flushes_pending_text_first() {
        assert_eq!(
            rows(&[message_chunk("m1", "Looking."), mcp_update("completed")]),
            [
                ("assistant", "Looking.".to_string()),
                ("tool_call", "dar.lookup_fruit".to_string()),
            ]
        );
        let in_progress = update(json!({ "sessionUpdate": "tool_call", "status": "in_progress" }));
        let mut assembler = AcpRowAssembler::default();
        assembler.push_line(&message_chunk("m1", "Looking."));
        let finished = assembler.push_line(&in_progress);
        assert_eq!(finished.len(), 1);
        assert_eq!(finished[0].text, "Looking.");
    }

    #[test]
    fn whitespace_only_text_gives_no_row() {
        assert!(rows(&[message_chunk("m1", " \n")]).is_empty());
    }

    #[test]
    fn ansi_only_text_gives_no_row() {
        assert!(rows(&[message_chunk("m1", "\u{1b}[31m \u{1b}[0m")]).is_empty());
    }

    #[test]
    fn empty_tool_title_and_name_fall_back() {
        let label = |title: &str, name: &str| {
            let line = update(json!({
                "sessionUpdate": "tool_call_update",
                "status": "completed",
                "title": title,
                "name": name
            }));
            classify_protocol_line("stdout", &line).text
        };
        assert_eq!(label("", "run_command"), "run_command");
        assert_eq!(label("", ""), "tool");
    }

    #[test]
    fn completed_mcp_call_is_a_tool_row_with_input_detail() {
        let row = classify_protocol_line("stdout", &mcp_update("completed"));
        assert_eq!(row.row_type, "tool_call");
        assert_eq!(row.text, "dar.lookup_fruit");
        let detail: Value = serde_json::from_str(&row.detail).unwrap();
        assert_eq!(detail["ToolName"], "lookup_fruit");
    }

    #[test]
    fn completed_shell_call_is_a_tool_row_with_its_title() {
        let line = update(json!({
            "sessionUpdate": "tool_call_update",
            "status": "completed",
            "name": "run_command",
            "title": "echo pears",
            "kind": "execute",
            "rawInput": { "CommandLine": "echo pears" }
        }));
        let row = classify_protocol_line("stdout", &line);
        assert_eq!(row.row_type, "tool_call");
        assert_eq!(row.text, "echo pears");
    }

    #[test]
    fn failed_call_is_an_error_row() {
        let row = classify_protocol_line("stdout", &mcp_update("failed"));
        assert_eq!(row.row_type, "error");
        assert_eq!(row.text, "dar.lookup_fruit");
    }

    #[test]
    fn chunks_and_protocol_noise_are_hidden() {
        let mut lines = vec![message_chunk("m1", "Hi"), thought_chunk("Hm")];
        for kind in [
            "tool_call",
            "usage_update",
            "available_commands_update",
            "config_option_update",
            "session_info_update",
            "plan",
            "current_mode_update",
            "user_message_chunk",
        ] {
            lines.push(update(json!({ "sessionUpdate": kind })));
        }
        for line in &lines {
            assert_eq!(
                classify_protocol_line("stdout", line).row_type,
                "",
                "{line}"
            );
        }
        assert!(is_acp_chunk_line(&lines[0]));
        assert!(is_acp_chunk_line(&lines[1]));
        assert!(!is_acp_chunk_line(&lines[2]));
    }

    #[test]
    fn json_rpc_error_response_is_an_error_row() {
        let line = r#"{"jsonrpc":"2.0","id":3,"error":{"code":-32602,"message":"bad level"}}"#;
        assert_eq!(rows(&[line.to_string()]), [("error", "bad level".into())]);
    }

    #[test]
    fn session_new_carries_bridge_and_system_prompt_only_when_present() {
        let bare = make_acp_session_new(2, "/ws/item", None, Some(""));
        assert_eq!(bare["method"], "session/new");
        assert_eq!(bare["params"]["cwd"], "/ws/item");
        assert_eq!(bare["params"]["mcpServers"], json!([]));
        assert!(bare["params"].get("_meta").is_none());

        let bridge = HostToolBridge {
            command: "/opt/dar".to_string(),
            args: vec!["__mcp-bridge".to_string()],
        };
        let full = make_acp_session_new(2, "/ws/item", Some(&bridge), Some("identity"));
        assert_eq!(
            full["params"]["mcpServers"],
            json!([{ "name": "dar", "command": "/opt/dar", "args": ["__mcp-bridge"], "env": [] }])
        );
        assert_eq!(
            full["params"]["_meta"]["antigravity"]["systemPrompt"]["append"],
            "identity"
        );
    }

    #[test]
    fn session_resume_shares_the_session_new_params() {
        let bridge = HostToolBridge {
            command: "/opt/dar".to_string(),
            args: vec!["__mcp-bridge".to_string()],
        };
        let new = make_acp_session_new(2, "/ws/item", Some(&bridge), Some("identity"));
        let resume = make_acp_session_resume(2, "s", "/ws/item", Some(&bridge), Some("identity"));
        assert_eq!(resume["method"], "session/resume");
        let mut expected = new["params"].clone();
        expected["sessionId"] = json!("s");
        assert_eq!(resume["params"], expected);

        let cancel = make_acp_session_cancel("s");
        assert_eq!(cancel["method"], "session/cancel");
        assert_eq!(cancel["params"], json!({ "sessionId": "s" }));
        assert!(cancel.get("id").is_none());
    }

    #[test]
    fn request_shapes() {
        let init = make_acp_initialize(1);
        assert_eq!(init["method"], "initialize");
        assert_eq!(init["params"]["protocolVersion"], 1);
        assert_eq!(init["params"]["clientCapabilities"]["terminal"], false);

        let config = make_acp_set_config_option(3, "s", "thought_level", "low");
        assert_eq!(config["method"], "session/set_config_option");
        assert_eq!(
            config["params"],
            json!({ "sessionId": "s", "configId": "thought_level", "value": "low" })
        );

        let prompt = make_acp_session_prompt(4, "s", "go");
        assert_eq!(prompt["method"], "session/prompt");
        assert_eq!(
            prompt["params"],
            json!({ "sessionId": "s", "prompt": [{ "type": "text", "text": "go" }] })
        );
    }

    #[test]
    fn permission_approval_prefers_an_allow_option() {
        let id = json!("request-1");
        let params = json!({ "options": [
            { "optionId": "no", "kind": "reject_once" },
            { "optionId": "yes", "kind": "allow_once" }
        ]});
        let response = make_acp_permission_approval(&id, &params);
        assert_eq!(response["id"], "request-1");
        assert_eq!(
            response["result"]["outcome"],
            json!({ "outcome": "selected", "optionId": "yes" })
        );

        let params = json!({ "options": [{ "optionId": "only", "kind": "other" }] });
        let response = make_acp_permission_approval(&id, &params);
        assert_eq!(response["result"]["outcome"]["optionId"], "only");

        let response = make_acp_permission_approval(&id, &json!({}));
        assert_eq!(response["result"]["outcome"]["outcome"], "cancelled");
    }
}
