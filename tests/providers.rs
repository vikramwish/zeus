//! Real loopback HTTP fixtures only; never external inference or credentials.
use serde_json::{json, Value};
use std::{
    io::{Read, Write},
    net::TcpListener,
    sync::{Arc, Mutex},
    thread,
    time::{Duration, Instant},
};
use zeus::{
    agent::{self, ToolHost},
    model::{ChatClient, Protocol},
};

struct Fixture {
    endpoint: String,
    requests: Arc<Mutex<Vec<(String, Value)>>>,
    worker: Option<thread::JoinHandle<()>>,
}
impl Fixture {
    fn new(replies: Vec<(u16, String)>) -> Self {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        listener.set_nonblocking(true).unwrap();
        let endpoint = format!("http://{}/inference", listener.local_addr().unwrap());
        let requests = Arc::new(Mutex::new(Vec::new()));
        let captured = requests.clone();
        let worker = thread::spawn(move || {
            for (status, body) in replies {
                let deadline = Instant::now() + Duration::from_secs(3);
                let mut stream = loop {
                    if let Ok((s, _)) = listener.accept() {
                        break s;
                    }
                    if Instant::now() >= deadline {
                        return;
                    }
                    thread::sleep(Duration::from_millis(2));
                };
                stream.set_nonblocking(false).unwrap();
                stream
                    .set_read_timeout(Some(Duration::from_secs(3)))
                    .unwrap();
                let mut header = Vec::new();
                let mut byte = [0];
                while !header.ends_with(b"\r\n\r\n") {
                    stream.read_exact(&mut byte).unwrap();
                    header.push(byte[0]);
                }
                let header = String::from_utf8(header).unwrap();
                let len: usize = header
                    .lines()
                    .find_map(|l| {
                        let (k, v) = l.split_once(':')?;
                        k.eq_ignore_ascii_case("content-length")
                            .then(|| v.trim().parse().unwrap())
                    })
                    .unwrap();
                let mut bytes = vec![0; len];
                stream.read_exact(&mut bytes).unwrap();
                captured
                    .lock()
                    .unwrap()
                    .push((header, serde_json::from_slice(&bytes).unwrap()));
                let content_type = if body.starts_with("event:")
                    || body.starts_with("data:")
                    || body.starts_with(':')
                {
                    "text/event-stream"
                } else {
                    "application/json"
                };
                let _ = write!(stream,"HTTP/1.1 {status} Fixture\r\nContent-Type: {content_type}\r\nContent-Length: {}\r\nConnection: close\r\n\r\n{body}",body.len());
            }
        });
        Self {
            endpoint,
            requests,
            worker: Some(worker),
        }
    }
    fn client(&self, protocol: Protocol) -> ChatClient {
        ChatClient::with_protocol(
            &self.endpoint,
            "vendor/model:any-version",
            Some("fixture-secret".into()),
            protocol,
        )
        .unwrap()
    }
}
impl Drop for Fixture {
    fn drop(&mut self) {
        self.worker.take().unwrap().join().unwrap();
    }
}
#[derive(Default)]
struct Host(Mutex<Vec<Value>>);
impl ToolHost for Host {
    fn schemas(&self) -> Vec<Value> {
        vec![
            json!({"type":"function","function":{"name":"inspect","description":"Inspect","parameters":{"type":"object","properties":{"path":{"type":"string"}}}}}),
        ]
    }
    fn call(&self, _: &str, args: Value) -> Result<Value, String> {
        self.0.lock().unwrap().push(args.clone());
        Ok(json!({"observed":args}))
    }
}
fn completed(output: Value) -> String {
    format!(
        "event: response.completed\ndata: {}\n\n",
        json!({"type":"response.completed","response":{"status":"completed","output":output}})
    )
}
fn anthropic(content: Value, stop: &str) -> String {
    json!({"type":"message","role":"assistant","content":content,"stop_reason":stop}).to_string()
}
#[test]
fn anthropic_full_tool_cycle_separates_auth_and_groups_results() {
    let output = json!([
        {"type":"tool_use","id":"c1","name":"inspect","input":{"path":"a"}},
        {"type":"text","text":"Checking"},
        {"type":"tool_use","id":"c2","name":"inspect","input":{"path":"b"}}
    ]);
    let server = Fixture::new(vec![
        (200, anthropic(output.clone(), "tool_use")),
        (
            200,
            anthropic(json!([{"type":"text","text":"finished"}]), "end_turn"),
        ),
    ]);
    let host = Host::default();
    let result = agent::run(
        &server.client(Protocol::Anthropic),
        &host,
        "system",
        "task",
        2,
    )
    .unwrap();
    assert_eq!(result.text, "finished");
    assert_eq!(result.tool_calls, 2);
    let requests = server.requests.lock().unwrap();
    for (headers, body) in requests.iter() {
        assert!(headers.to_lowercase().contains("x-api-key: fixture-secret"));
        assert!(headers
            .to_lowercase()
            .contains("anthropic-version: 2023-06-01"));
        assert!(!headers.to_lowercase().contains("authorization:"));
        assert_eq!(body["system"], json!([{"type":"text","text":"system"}]));
        assert_eq!(body["stream"], false);
        assert!(body["max_tokens"]
            .as_u64()
            .is_some_and(|n| n > 0 && n <= 8192));
        assert_eq!(
            body["tools"][0]["input_schema"],
            host.schemas()[0]["function"]["parameters"]
        );
    }
    let messages = requests[1].1["messages"].as_array().unwrap();
    assert_eq!(messages.len(), 3);
    assert_eq!(messages[1]["content"], output);
    assert_eq!(messages[2]["role"], "user");
    assert_eq!(
        messages[2]["content"],
        json!([
            {"type":"tool_result","tool_use_id":"c1","content":"{\"observed\":{\"path\":\"a\"}}"},
            {"type":"tool_result","tool_use_id":"c2","content":"{\"observed\":{\"path\":\"b\"}}"}
        ])
    );
    assert_eq!(
        serde_json::from_value::<Protocol>(json!("anthropic")).unwrap(),
        Protocol::Anthropic
    );
}

#[test]
fn responses_rejects_truncated_failed_and_malformed_streams_without_dispatch() {
    let partial = "event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"call_id\":\"c1\",\"name\":\"inspect\",\"arguments\":\"{}\"}}\n\n";
    let mut cases = vec![
        partial.to_string(),
        "data: fixture-secret\n\n".into(),
        "data: [DONE]\n\n".into(),
        completed(text_output()).trim_end().to_string(),
        completed(text_output()).replace("event: response.completed", "event: response.failed"),
        completed(text_output()).replace("\"status\":\"completed\"", "\"status\":\"incomplete\""),
        completed(json!([])),
        completed(json!([{"type":"web_search_call","status":"completed"}])),
        format!(":{}", "x".repeat(2 * 1024 * 1024)),
    ];
    for kind in ["response.failed", "response.incomplete", "error"] {
        cases.push(format!("{partial}event: {kind}\ndata: {{\"type\":\"{kind}\",\"error\":\"fixture-secret\"}}\n\n"));
    }
    for body in cases {
        let server = Fixture::new(vec![(200, body)]);
        let host = Host::default();
        let error =
            agent::run(&server.client(Protocol::Responses), &host, "s", "t", 2).unwrap_err();
        assert!(!error.contains("fixture-secret"));
        assert!(host.0.lock().unwrap().is_empty());
        assert_eq!(server.requests.lock().unwrap().len(), 1);
    }
}

#[test]
fn anthropic_rejects_incomplete_and_unsupported_capabilities() {
    let tool = json!({"type":"tool_use","id":"c1","name":"inspect","input":{}});
    let mut cases = Vec::new();
    for stop in [
        "max_tokens",
        "pause_turn",
        "stop_sequence",
        "model_context_window_exceeded",
        "end_turn",
    ] {
        cases.push(anthropic(json!([tool.clone()]), stop));
    }
    for bad in [
        json!({"type":"thinking","thinking":"fixture-secret","signature":"opaque"}),
        json!({"type":"server_tool_use","name":"bash"}),
        json!({"type":"tool_use","id":"bad","name":"inspect","input":[]}),
        json!({"type":"text","text":2}),
    ] {
        cases.push(anthropic(json!([tool.clone(), bad]), "tool_use"));
    }
    cases.push(anthropic(json!([]), "end_turn"));
    cases.push(anthropic(
        json!([{"type":"text","text":"x".repeat(2*1024*1024)}]),
        "end_turn",
    ));
    for body in cases {
        let server = Fixture::new(vec![(200, body)]);
        let host = Host::default();
        let error =
            agent::run(&server.client(Protocol::Anthropic), &host, "s", "t", 2).unwrap_err();
        assert!(!error.contains("fixture-secret"));
        assert!(host.0.lock().unwrap().is_empty());
    }
}

#[test]
fn provider_tools_still_require_whole_batch_validation() {
    for protocol in [Protocol::Responses, Protocol::Anthropic] {
        for (name, args, id) in [
            ("unknown", "{}", "bad"),
            ("inspect", "[]", "bad"),
            ("inspect", "{}", "c1"),
            ("inspect", "{}", "bad id"),
        ] {
            let body = if protocol == Protocol::Responses {
                completed(json!([
                    {"type":"function_call","call_id":"c1","name":"inspect","arguments":"{}"},
                    {"type":"function_call","call_id":id,"name":name,"arguments":args}
                ]))
            } else {
                anthropic(
                    json!([
                        {"type":"tool_use","id":"c1","name":"inspect","input":{}},
                        {"type":"tool_use","id":id,"name":name,"input":serde_json::from_str::<Value>(args).unwrap()}
                    ]),
                    "tool_use",
                )
            };
            let server = Fixture::new(vec![(200, body)]);
            let host = Host::default();
            assert!(agent::run(&server.client(protocol), &host, "s", "t", 2).is_err());
            assert!(host.0.lock().unwrap().is_empty());
        }
    }
}

#[test]
fn protocol_failures_never_retry_fallback_or_echo_provider_secrets() {
    for protocol in [
        Protocol::ChatCompletions,
        Protocol::Responses,
        Protocol::Anthropic,
    ] {
        for status in [400, 401, 403, 429, 500, 302] {
            let server = Fixture::new(vec![(
                status,
                "fixture-secret https://secret.invalid?token=fixture-secret".into(),
            )]);
            let error = server.client(protocol).complete(&[], &[]).unwrap_err();
            assert!(!error.contains("fixture-secret"));
            assert!(!error.contains("secret.invalid"));
            assert_eq!(server.requests.lock().unwrap().len(), 1);
        }
        for endpoint in [
            "http://example.com/",
            "https://u:fixture-secret@example.com/",
            "https://example.com/#x",
        ] {
            assert!(ChatClient::with_protocol(endpoint, "any", None, protocol).is_err());
        }
    }
}

#[test]
fn providers_bound_transcripts_and_reject_multimodal_inputs_before_connecting() {
    for protocol in [Protocol::Responses, Protocol::Anthropic] {
        let server = Fixture::new(vec![]);
        for input in [
            json!({"role":"user","content":"x".repeat(4*1024*1024)}),
            json!({"role":"user","content":[{"type":"image_url","image_url":{"url":"https://example.com"}}]}),
        ] {
            assert!(server.client(protocol).complete(&[input], &[]).is_err());
        }
        assert!(server
            .client(protocol)
            .complete(&[], &[json!({"type":"web_search"})])
            .is_err());
        assert!(server.requests.lock().unwrap().is_empty());
    }
}

#[test]
fn replay_metadata_cannot_hide_a_tool_call() {
    for protocol in [Protocol::Responses, Protocol::Anthropic] {
        let server = Fixture::new(vec![]);
        let mut message = json!({"role":"assistant","content":"fine","tool_calls":[]});
        if protocol == Protocol::Responses {
            message["_responses_output"] = json!([{"type":"function_call","call_id":"hidden","name":"inspect","arguments":"{}"}]);
        } else {
            message["_anthropic_content"] =
                json!([{"type":"tool_use","id":"hidden","name":"inspect","input":{}}]);
        }
        assert!(server.client(protocol).complete(&[message], &[]).is_err());
        assert!(server.requests.lock().unwrap().is_empty());
    }
}

#[test]
fn responses_reads_chunked_terminal_event_without_waiting_for_eof() {
    let listener = TcpListener::bind("127.0.0.1:0").unwrap();
    let endpoint = format!("http://{}/v1/responses", listener.local_addr().unwrap());
    let (done, wait) = std::sync::mpsc::channel();
    let worker = thread::spawn(move || {
        let (mut stream, _) = listener.accept().unwrap();
        stream
            .set_read_timeout(Some(Duration::from_secs(3)))
            .unwrap();
        let mut header = Vec::new();
        let mut byte = [0];
        while !header.ends_with(b"\r\n\r\n") {
            stream.read_exact(&mut byte).unwrap();
            header.push(byte[0]);
        }
        let header = String::from_utf8(header).unwrap();
        assert!(!header.to_lowercase().contains("authorization:"));
        assert!(!header.to_lowercase().contains("x-api-key:"));
        let len: usize = header
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                name.eq_ignore_ascii_case("content-length")
                    .then(|| value.trim().parse().unwrap())
            })
            .unwrap();
        stream.read_exact(&mut vec![0; len]).unwrap();
        write!(stream,"HTTP/1.1 200 OK\r\nContent-Type: text/event-stream; charset=utf-8\r\nTransfer-Encoding: chunked\r\n\r\n").unwrap();
        for chunk in completed(text_output()).as_bytes().chunks(7) {
            write!(stream, "{:x}\r\n", chunk.len()).unwrap();
            stream.write_all(chunk).unwrap();
            stream.write_all(b"\r\n").unwrap();
        }
        // No EOF or terminating HTTP chunk until the client has consumed completed.
        wait.recv_timeout(Duration::from_secs(3))
            .expect("client waited for EOF");
    });
    let result = ChatClient::with_protocol(&endpoint, "local/arbitrary", None, Protocol::Responses)
        .unwrap()
        .complete(&[], &[]);
    done.send(()).unwrap();
    worker.join().unwrap();
    assert_eq!(result.unwrap()["content"], "finished");
}

#[test]
fn responses_uses_only_completed_output_and_supports_sse_comments_crlf_multiline() {
    let pending="event: response.output_item.done\ndata: {\"type\":\"response.output_item.done\",\"item\":{\"type\":\"function_call\",\"name\":\"inspect\",\"arguments\":\"{}\"}}\n\n";
    let terminal = completed(text_output()).replace("data: {", "data: {\ndata: ");
    let body = format!(": heartbeat\n\n{pending}{terminal}").replace('\n', "\r\n");
    let server = Fixture::new(vec![(200, body)]);
    let host = Host::default();
    let result = agent::run(&server.client(Protocol::Responses), &host, "s", "t", 1).unwrap();
    assert_eq!(result.text, "finished");
    assert!(host.0.lock().unwrap().is_empty());
}

fn text_output() -> Value {
    json!([{"type":"message","id":"m1","status":"completed","role":"assistant","content":[{"type":"output_text","text":"finished","annotations":[]}]}])
}
#[test]
fn responses_tool_cycle_preserves_optional_message_phase() {
    for phase in [None, Some(Value::Null), Some(json!("commentary"))] {
        let mut update = json!({"type":"message","id":"update","status":"completed","role":"assistant","content":[{"type":"output_text","text":"Checking","annotations":[]}]});
        if let Some(phase) = phase {
            update["phase"] = phase;
        }
        let call = json!({"type":"function_call","call_id":"c1","name":"inspect","arguments":"{\"path\":\"a\"}"});
        let mut final_output = text_output();
        final_output[0]["phase"] = json!("final_answer");
        let server = Fixture::new(vec![
            (200, completed(json!([update.clone(), call.clone()]))),
            (200, completed(final_output.clone())),
            (200, completed(text_output())),
        ]);
        let client = server.client(Protocol::Responses);
        let host = Host::default();
        let result = agent::run(&client, &host, "system", "task", 2).unwrap();
        assert_eq!(result.text, "finished");
        assert_eq!(result.tool_calls, 1);
        assert_eq!(*host.0.lock().unwrap(), vec![json!({"path":"a"})]);
        // Replay the final answer too, as on a subsequent user turn.
        let mut messages = result.messages;
        messages.push(json!({"role":"user","content":"continue"}));
        client.complete(&messages, &host.schemas()).unwrap();
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), 3);
        let input = requests[1].1["input"].as_array().unwrap();
        assert_eq!(input[2], update);
        assert_eq!(input[3], call);
        assert_eq!(
            input[4],
            json!({"type":"function_call_output","call_id":"c1","output":"{\"observed\":{\"path\":\"a\"}}"})
        );
        let continued = requests[2].1["input"].as_array().unwrap();
        assert_eq!(&continued[..5], input);
        assert_eq!(continued[5], final_output[0]);
        assert_eq!(continued[6], json!({"role":"user","content":"continue"}));
    }
}

#[test]
fn responses_rejects_invalid_message_phase_before_dispatch_or_replay() {
    for phase in [
        json!("fixture-secret"),
        json!(""),
        json!(false),
        json!(1),
        json!([]),
        json!({"phase":"commentary"}),
    ] {
        let mut output = text_output();
        output[0]["phase"] = phase;
        // Even an otherwise valid call preceding the malformed message must not run.
        output.as_array_mut().unwrap().insert(
            0,
            json!({"type":"function_call","call_id":"c1","name":"inspect","arguments":"{}"}),
        );
        let server = Fixture::new(vec![(200, completed(output.clone()))]);
        let host = Host::default();
        let error =
            agent::run(&server.client(Protocol::Responses), &host, "s", "t", 1).unwrap_err();
        assert_eq!(error, "invalid Responses message phase");
        assert!(host.0.lock().unwrap().is_empty());
        assert_eq!(server.requests.lock().unwrap().len(), 1);

        let replay_server = Fixture::new(vec![]);
        let message = json!({"role":"assistant","content":"finished","tool_calls":[{"type":"function","id":"c1","function":{"name":"inspect","arguments":"{}"}}],"_responses_output":output});
        let error = replay_server
            .client(Protocol::Responses)
            .complete(&[message], &host.schemas())
            .unwrap_err();
        assert_eq!(error, "invalid Responses message phase");
        assert!(replay_server.requests.lock().unwrap().is_empty());
    }
}

#[test]
fn responses_full_tool_cycle_preserves_reasoning_and_auth() {
    let output = json!([
        {"type":"reasoning","id":"r1","summary":[],"encrypted_content":"opaque"},
        {"type":"function_call","id":"f1","status":"completed","call_id":"c1","name":"inspect","arguments":"{\"path\":\"a\"}"},
        {"type":"function_call","id":"f2","status":"completed","call_id":"c2","name":"inspect","arguments":"{\"path\":\"b\"}"}
    ]);
    let server = Fixture::new(vec![
        (200, completed(output.clone())),
        (200, completed(text_output())),
    ]);
    let host = Host::default();
    let result = agent::run(
        &server.client(Protocol::Responses),
        &host,
        "system",
        "task",
        2,
    )
    .unwrap();
    assert_eq!(result.text, "finished");
    assert_eq!(result.tool_calls, 2);
    let requests = server.requests.lock().unwrap();
    for (headers, body) in requests.iter() {
        assert!(headers
            .to_lowercase()
            .contains("authorization: bearer fixture-secret"));
        assert!(!headers.to_lowercase().contains("x-api-key"));
        assert_eq!(body["stream"], true);
        assert_eq!(body["store"], false);
        assert_eq!(body["model"], "vendor/model:any-version");
        assert_eq!(body["tools"][0]["name"], "inspect");
        assert_eq!(body["tools"][0]["strict"], false);
        assert_eq!(
            body["tools"][0]["parameters"],
            host.schemas()[0]["function"]["parameters"]
        );
    }
    let input = requests[1].1["input"].as_array().unwrap();
    assert_eq!(&input[2..5], output.as_array().unwrap());
    assert_eq!(
        input[5],
        json!({"type":"function_call_output","call_id":"c1","output":"{\"observed\":{\"path\":\"a\"}}"})
    );
    assert_eq!(input[6]["call_id"], "c2");
    assert_eq!(
        serde_json::to_value(Protocol::default()).unwrap(),
        "chat_completions"
    );
    assert_eq!(
        serde_json::from_value::<Protocol>(json!("responses")).unwrap(),
        Protocol::Responses
    );
}

struct MultiTurnHost {
    tool_count: usize,
    payload_bytes: usize,
    compaction_limit: usize,
    calls: Mutex<usize>,
}
impl ToolHost for MultiTurnHost {
    fn schemas(&self) -> Vec<Value> {
        (0..self.tool_count)
            .map(|i| {
                let name = if i == 0 {
                    "inspect".to_string()
                } else {
                    format!("tool_{i}")
                };
                json!({
                    "type": "function",
                    "function": {
                        "name": name,
                        "description": format!("Tool {i} description with schema metadata"),
                        "parameters": {
                            "type": "object",
                            "properties": {
                                "path": {"type": "string", "description": "Target path"},
                                "step": {"type": "integer", "description": "Turn index"},
                                "options": {
                                    "type": "object",
                                    "properties": {
                                        "recursive": {"type": "boolean"},
                                        "max_depth": {"type": "integer"}
                                    }
                                }
                            },
                            "required": ["path"]
                        }
                    }
                })
            })
            .collect()
    }
    fn call(&self, _: &str, args: Value) -> Result<Value, String> {
        let mut count = self.calls.lock().unwrap();
        *count += 1;
        let step = args["step"].as_u64().unwrap_or(0);
        Ok(json!({
            "step": args["step"],
            "data": format!("SENTINEL_STEP_{step}:{}", "x".repeat(self.payload_bytes)),
        }))
    }
    fn compaction_threshold(&self) -> usize {
        self.compaction_limit
    }
}

#[test]
fn multi_turn_64_with_tool_calls_and_replay_metadata() {
    const TURNS: usize = 64;
    for protocol in [
        Protocol::Responses,
        Protocol::Anthropic,
        Protocol::ChatCompletions,
    ] {
        let mut replies = Vec::with_capacity(TURNS);
        for turn in 1..TURNS {
            let call_id = format!("call_{turn}");
            let path = format!("src/file_{turn}.rs");
            let reply = match protocol {
                Protocol::Responses => completed(json!([
                    {"type":"reasoning","id":format!("r_{turn}"),"summary":[{"type":"summary_text","text":"analyzing"}],"encrypted_content":"opaque"},
                    {"type":"message","id":format!("m_{turn}"),"status":"completed","role":"assistant","phase":"commentary","content":[{"type":"output_text","text":format!("step {turn}"),"annotations":[]}]},
                    {"type":"function_call","id":format!("f_{turn}"),"status":"completed","call_id":call_id,"name":"inspect","arguments":json!({"path":path,"step":turn}).to_string()}
                ])),
                Protocol::Anthropic => anthropic(
                    json!([
                        {"type":"text","text":format!("step {turn}")},
                        {"type":"tool_use","id":call_id,"name":"inspect","input":{"path":path,"step":turn}}
                    ]),
                    "tool_use",
                ),
                Protocol::ChatCompletions => json!({
                    "choices": [{
                        "finish_reason": "tool_calls",
                        "message": {
                            "role": "assistant",
                            "content": format!("step {turn}"),
                            "tool_calls": [{
                                "id": call_id,
                                "type": "function",
                                "function": {
                                    "name": "inspect",
                                    "arguments": json!({"path":path,"step":turn}).to_string()
                                }
                            }]
                        }
                    }]
                })
                .to_string(),
            };
            replies.push((200, reply));
        }
        let final_reply = match protocol {
            Protocol::Responses => completed(json!([
                {"type":"message","id":"m_final","status":"completed","role":"assistant","phase":"final_answer","content":[{"type":"output_text","text":"done","annotations":[]}]}
            ])),
            Protocol::Anthropic => anthropic(json!([{"type":"text","text":"done"}]), "end_turn"),
            Protocol::ChatCompletions => json!({
                "choices": [{
                    "finish_reason": "stop",
                    "message": {"role": "assistant", "content": "done"}
                }]
            })
            .to_string(),
        };
        replies.push((200, final_reply));

        let server = Fixture::new(replies);
        let host = MultiTurnHost {
            tool_count: 20,
            payload_bytes: 4096,
            compaction_limit: 4 * 1024 * 1024,
            calls: Mutex::new(0),
        };
        let started = Instant::now();
        let result = agent::run(&server.client(protocol), &host, "system", "task", TURNS).unwrap();
        let elapsed = started.elapsed();
        eprintln!("64-turn {protocol:?} elapsed: {elapsed:?}");

        assert_eq!(result.text, "done");
        assert_eq!(result.tool_calls, TURNS - 1);
        assert_eq!(*host.calls.lock().unwrap(), TURNS - 1);

        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), TURNS);
        let (_, last_body) = requests.last().unwrap();
        assert_eq!(last_body["tools"].as_array().unwrap().len(), 20);
        match protocol {
            Protocol::Responses => {
                // system + user + 63 * (reasoning + message + function_call + function_call_output)
                let input = last_body["input"].as_array().unwrap();
                assert_eq!(input.len(), 2 + (TURNS - 1) * 4);
                assert_eq!(input[2]["type"], "reasoning");
                assert_eq!(input[3]["phase"], "commentary");
                assert_eq!(input[4]["type"], "function_call");
                assert_eq!(input[5]["type"], "function_call_output");
            }
            Protocol::Anthropic => {
                // user + 63 * (assistant + user tool_result)
                let messages = last_body["messages"].as_array().unwrap();
                assert_eq!(messages.len(), 1 + (TURNS - 1) * 2);
                assert_eq!(messages[1]["role"], "assistant");
                assert_eq!(messages[1]["content"][1]["type"], "tool_use");
                assert_eq!(messages[2]["role"], "user");
                assert_eq!(messages[2]["content"][0]["type"], "tool_result");
            }
            Protocol::ChatCompletions => {
                // system + user + 63 * (assistant + tool)
                let messages = last_body["messages"].as_array().unwrap();
                assert_eq!(messages.len(), 2 + (TURNS - 1) * 2);
            }
        }
    }
}

fn tool_output_for_call<'a>(protocol: Protocol, body: &'a Value, call_id: &str) -> &'a str {
    match protocol {
        Protocol::Responses => body["input"]
            .as_array()
            .unwrap()
            .iter()
            .find(|item| item["type"] == "function_call_output" && item["call_id"] == call_id)
            .unwrap()["output"]
            .as_str()
            .unwrap(),
        Protocol::Anthropic => body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find_map(|m| {
                m["content"].as_array().and_then(|blocks| {
                    blocks
                        .iter()
                        .find(|b| b["type"] == "tool_result" && b["tool_use_id"] == call_id)
                })
            })
            .unwrap()["content"]
            .as_str()
            .unwrap(),
        Protocol::ChatCompletions => body["messages"]
            .as_array()
            .unwrap()
            .iter()
            .find(|m| m["role"] == "tool" && m["tool_call_id"] == call_id)
            .unwrap()["content"]
            .as_str()
            .unwrap(),
    }
}

fn tool_call_reply(protocol: Protocol, turn: usize) -> String {
    let call_id = format!("c{turn}");
    let args = json!({"path": "a", "step": turn});
    match protocol {
        Protocol::Responses => completed(json!([
            {"type":"function_call","id":format!("f{turn}"),"status":"completed","call_id":call_id,"name":"inspect","arguments":args.to_string()}
        ])),
        Protocol::Anthropic => anthropic(
            json!([{"type":"tool_use","id":call_id,"name":"inspect","input":args}]),
            "tool_use",
        ),
        Protocol::ChatCompletions => json!({
            "choices": [{
                "finish_reason": "tool_calls",
                "message": {
                    "role": "assistant",
                    "content": null,
                    "tool_calls": [{
                        "id": call_id,
                        "type": "function",
                        "function": {"name": "inspect", "arguments": args.to_string()}
                    }]
                }
            }]
        })
        .to_string(),
    }
}

fn finished_reply(protocol: Protocol) -> String {
    match protocol {
        Protocol::Responses => completed(text_output()),
        Protocol::Anthropic => anthropic(json!([{"type":"text","text":"finished"}]), "end_turn"),
        Protocol::ChatCompletions => json!({
            "choices": [{
                "finish_reason": "stop",
                "message": {"role": "assistant", "content": "finished"}
            }]
        })
        .to_string(),
    }
}

#[test]
fn compaction_refreshes_elided_tool_results_across_protocols() {
    const TURNS: usize = 8;
    for protocol in [
        Protocol::Responses,
        Protocol::Anthropic,
        Protocol::ChatCompletions,
    ] {
        let mut replies = Vec::with_capacity(TURNS);
        for turn in 1..TURNS {
            replies.push((200, tool_call_reply(protocol, turn)));
        }
        replies.push((200, finished_reply(protocol)));
        let server = Fixture::new(replies);
        let host = MultiTurnHost {
            tool_count: 1,
            payload_bytes: 16 * 1024,
            compaction_limit: 64 * 1024,
            calls: Mutex::new(0),
        };
        let result = agent::run(&server.client(protocol), &host, "s", "t", TURNS).unwrap();
        assert_eq!(result.text, "finished");
        let requests = server.requests.lock().unwrap();
        assert_eq!(requests.len(), TURNS);

        // Before compaction, c1 carried its full sentinel payload.
        assert!(
            tool_output_for_call(protocol, &requests[1].1, "c1").contains("SENTINEL_STEP_1:"),
            "expected unelided c1 payload before compaction for {protocol:?}"
        );

        let (_, last_body) = requests.last().unwrap();
        let last_wire = last_body.to_string();
        // 7 tool calls with PROTECT_LAST_TOOL_RESULTS = 4 elides c1..=c3 and keeps c4..=c7.
        for elided_step in 1..=3 {
            let call_id = format!("c{elided_step}");
            let output = tool_output_for_call(protocol, last_body, &call_id);
            assert!(
                output.starts_with("{\"elided\":true"),
                "expected compacted tool result for {call_id} in {protocol:?}, got: {output}"
            );
            let sentinel = format!("SENTINEL_STEP_{elided_step}:");
            assert!(
                !last_wire.contains(&sentinel),
                "elided content {sentinel} must not be replayed in {protocol:?}"
            );
        }
        for protected_step in 4..TURNS {
            let call_id = format!("c{protected_step}");
            let output = tool_output_for_call(protocol, last_body, &call_id);
            let sentinel = format!("SENTINEL_STEP_{protected_step}:");
            assert!(
                output.contains(&sentinel),
                "protected tool result {call_id} lost its content in {protocol:?}"
            );
        }
    }
}

#[test]
fn provider_overflow_compaction_invalidates_cached_tool_results_across_protocols() {
    for protocol in [
        Protocol::Responses,
        Protocol::Anthropic,
        Protocol::ChatCompletions,
    ] {
        let replies = vec![
            (200, tool_call_reply(protocol, 1)),
            (200, tool_call_reply(protocol, 2)),
            (
                400,
                json!({"error": {"message": "context_length_exceeded: prompt is too long"}})
                    .to_string(),
            ),
            (200, finished_reply(protocol)),
        ];
        let server = Fixture::new(replies);
        let host = MultiTurnHost {
            tool_count: 1,
            payload_bytes: 16 * 1024,
            compaction_limit: 4 * 1024 * 1024,
            calls: Mutex::new(0),
        };
        let result = agent::run(&server.client(protocol), &host, "s", "t", 5).unwrap();
        assert_eq!(result.text, "finished");

        let requests = server.requests.lock().unwrap();
        assert_eq!(
            requests.len(),
            4,
            "expected one overflow retry for {protocol:?}"
        );

        // Request 3 (index 2) was serialized and validated in RequestSession before the 400.
        let overflow_wire = requests[2].1.to_string();
        assert!(overflow_wire.contains("SENTINEL_STEP_1:"));
        assert!(overflow_wire.contains("SENTINEL_STEP_2:"));

        // Request 4 (index 3) is the immediate retry after overflow compaction (keep_last = 1).
        let retry_body = &requests[3].1;
        let retry_wire = retry_body.to_string();
        let c1_output = tool_output_for_call(protocol, retry_body, "c1");
        assert!(
            c1_output.starts_with("{\"elided\":true"),
            "expected c1 to be elided on overflow retry for {protocol:?}, got: {c1_output}"
        );
        assert!(
            !retry_wire.contains("SENTINEL_STEP_1:"),
            "elided c1 content was replayed on overflow retry for {protocol:?}"
        );
        let c2_output = tool_output_for_call(protocol, retry_body, "c2");
        assert!(
            c2_output.contains("SENTINEL_STEP_2:"),
            "most recent tool result c2 must survive overflow compaction for {protocol:?}"
        );
    }
}

#[test]
fn replay_validation_normalizes_fields_and_rejects_tampered_arguments() {
    // Responses: extra fields are stripped and output_text annotations are normalized to [].
    let server = Fixture::new(vec![(200, completed(text_output()))]);
    let message = json!({
        "role": "assistant",
        "content": "hello",
        "tool_calls": [],
        "_responses_output": [{
            "type": "message",
            "id": "m1",
            "status": "completed",
            "role": "assistant",
            "extra_field": "must_be_dropped",
            "content": [{
                "type": "output_text",
                "text": "hello",
                "annotations": [{"type": "url_citation", "url": "https://example.com"}],
                "extra_part_field": true
            }]
        }]
    });
    server
        .client(Protocol::Responses)
        .complete(&[message], &[])
        .unwrap();
    let requests = server.requests.lock().unwrap();
    let replayed = &requests[0].1["input"][0];
    assert_eq!(
        *replayed,
        json!({
            "type": "message",
            "id": "m1",
            "status": "completed",
            "role": "assistant",
            "content": [{"type": "output_text", "text": "hello", "annotations": []}]
        })
    );

    // Tampered tool_calls arguments must be rejected before connecting for both protocols.
    for protocol in [Protocol::Responses, Protocol::Anthropic] {
        let server = Fixture::new(vec![]);
        let mut msg = json!({
            "role": "assistant",
            "content": "",
            "tool_calls": [{
                "type": "function",
                "id": "c1",
                "function": {"name": "inspect", "arguments": "{\"path\":\"tampered\"}"}
            }]
        });
        if protocol == Protocol::Responses {
            msg["_responses_output"] = json!([{
                "type": "function_call",
                "call_id": "c1",
                "name": "inspect",
                "arguments": "{\"path\":\"original\"}"
            }]);
        } else {
            msg["_anthropic_content"] = json!([{
                "type": "tool_use",
                "id": "c1",
                "name": "inspect",
                "input": {"path": "original"}
            }]);
        }
        assert!(server.client(protocol).complete(&[msg], &[]).is_err());
        assert!(server.requests.lock().unwrap().is_empty());
    }
}
