//! A Model Context Protocol server (Streamable HTTP, JSON replies only) for the mouse
//! board.
//! Each tool is a request to the HTTP API beside it, so it checks, behaves and fails
//! as the API does, without authentication like the API.

use axum::{
    Router,
    body::{Body, Bytes, to_bytes},
    http::{HeaderMap, Request, StatusCode, header},
    response::{IntoResponse, Response},
};
use serde_json::{Value, json};
use tower::ServiceExt;

/// The protocol versions spoken; the first is answered when the client asks for
/// another.
const VERSIONS: [&str; 3] = ["2025-06-18", "2025-03-26", "2024-11-05"];

/// Answers one JSON-RPC message posted to `/mcp`, calling `api` for the tools.
///
/// The board is a real mouse, so a web page must not reach the tools: a request that is
/// not sent as JSON is refused (a page can send other kinds to any site without asking
/// it first), and the server refuses one that says it comes from a page of another site
/// before it gets here.
pub async fn handle(api: Router, headers: HeaderMap, body: Bytes) -> Response {
    let json = headers
        .get(header::CONTENT_TYPE)
        .and_then(|kind| kind.to_str().ok())
        .and_then(|kind| kind.split(';').next())
        .is_some_and(|kind| kind.trim().eq_ignore_ascii_case("application/json"));
    if !json {
        return StatusCode::UNSUPPORTED_MEDIA_TYPE.into_response();
    }
    let Ok(message) = serde_json::from_slice::<Value>(&body) else {
        return reply(
            StatusCode::BAD_REQUEST,
            &Value::Null,
            Err((-32700, "parse error")),
        );
    };
    let Some(id) = message
        .get("id")
        .filter(|_| message.get("method").is_some())
    else {
        // A notification or a response: nothing to answer.
        return StatusCode::ACCEPTED.into_response();
    };
    let params = &message["params"];
    let result = match message["method"].as_str().unwrap_or_default() {
        "initialize" => {
            let asked = params["protocolVersion"].as_str().unwrap_or_default();
            Ok(json!({
                "protocolVersion": VERSIONS.iter().find(|v| **v == asked).unwrap_or(&VERSIONS[0]),
                "capabilities": { "tools": {} },
                "serverInfo": { "name": "windows-link", "version": env!("CARGO_PKG_VERSION") },
            }))
        }
        "ping" => Ok(json!({})),
        "tools/list" => Ok(json!({ "tools": tools() })),
        "tools/call" => call(api, params).await,
        _ => Err((-32601, "method not found")),
    };
    reply(StatusCode::OK, id, result)
}

fn reply(status: StatusCode, id: &Value, result: Result<Value, (i64, &str)>) -> Response {
    let body = match result {
        Ok(result) => json!({ "jsonrpc": "2.0", "id": id, "result": result }),
        Err((code, message)) => {
            json!({ "jsonrpc": "2.0", "id": id, "error": { "code": code, "message": message } })
        }
    };
    (
        status,
        [(header::CONTENT_TYPE, "application/json")],
        body.to_string(),
    )
        .into_response()
}

/// Calls the API for the tool in `params`; the API's answer is the tool's text (or image
/// plus metadata text for inline screenshots), an error status its error.
async fn call(api: Router, params: &Value) -> Result<Value, (i64, &'static str)> {
    // The path of the request; the tool's arguments are its body, the program
    // (`process`) included, so the caller says which window to inspect or operate on.
    let name = params["name"].as_str().unwrap_or_default();
    let path = match name {
        "list_buttons" => None,
        "mouse_click" => Some("/mouse/click"),
        "mouse_drag" => Some("/mouse/drag"),
        "mouse_wheel" => Some("/mouse/wheel"),
        "window_state" => Some("/window/state"),
        "window_screenshot" => Some("/window/screenshot"),
        _ => return Err((-32602, "unknown tool")),
    };
    let request = Request::builder().header(header::CONTENT_TYPE, "application/json");
    let request = match path {
        None => request.method("GET").uri("/buttons").body(Body::empty()),
        Some(path) => {
            let arguments = params["arguments"].as_object().cloned().unwrap_or_default();
            request
                .method("POST")
                .uri(path)
                .body(Body::from(Value::Object(arguments).to_string()))
        }
    }
    .map_err(|_| (-32603, "internal error"))?;
    let Ok(response) = api.oneshot(request).await;
    let failed = !response.status().is_success();
    let text = to_bytes(response.into_body(), usize::MAX)
        .await
        .map_or_else(
            |_| String::new(),
            |b| String::from_utf8_lossy(&b).into_owned(),
        );
    if !failed
        && name == "window_screenshot"
        && let Ok(mut body) = serde_json::from_str::<Value>(&text)
        && body.get("output").and_then(Value::as_str) == Some("inline")
        && let Some(data) = body.as_object_mut().and_then(|obj| obj.remove("data"))
        && let Some(data) = data.as_str()
        && let Some(mime_type) = body.get("mime_type").and_then(Value::as_str)
    {
        return Ok(json!({
            "content": [
                { "type": "image", "data": data, "mimeType": mime_type },
                { "type": "text", "text": body.to_string() },
            ],
            "isError": false,
        }));
    }
    Ok(json!({
        "content": [{ "type": "text", "text": if text.is_empty() { "null".to_owned() } else { text } }],
        "isError": failed,
    }))
}

/// The tools with the schemas of their arguments.
fn tools() -> Value {
    let process = json!({ "type": "string",
        "description": "操作・確認する窓を持つプログラムの実行ファイル名（例: BlueArchive.exe、notepad.exe）。動いているプログラムなら、設定に無いものも指定できる。パスは付けない" });
    let across = |what: &str| {
        json!({ "type": "number", "minimum": 0, "maximum": 1,
            "description": format!("{what}。窓の表示領域の左端を0、右端を1とした横の位置") })
    };
    let down = |what: &str| {
        json!({ "type": "number", "minimum": 0, "maximum": 1,
            "description": format!("{what}。窓の表示領域の上端を0、下端を1とした縦の位置") })
    };
    let button = json!({ "type": "string", "enum": ["left", "right", "middle"],
        "description": "押すボタン（省くと left）" });
    json!([
        { "name": "list_buttons",
          "description": "ボタンの一覧（id・type・label・state）。type が automation.hold のボタンの state.held が true の間（ユーザーが操作中）、マウスの道具は user_operating で失敗する",
          "inputSchema": { "type": "object", "properties": {} } },
        { "name": "mouse_click",
          "description": "process で指定したプログラムの窓の中の点を、本物のUSBマウス（マウスボード）でクリックする。その窓を前に出し、カーソルをその点へ移して押す（カーソルはその点に残る）。管理者権限で動くプログラムにも届く。そのプログラムに窓が無いと no_window、ほかの窓がその点を覆っていると covered で失敗する",
          "inputSchema": { "type": "object", "required": ["process", "x", "y"], "properties": {
              "process": process, "x": across("クリックする点"), "y": down("クリックする点"), "button": button,
              "count": { "type": "integer", "minimum": 1, "maximum": 2,
                  "description": "押す回数（省くと1、2でダブルクリック）" } } } },
        { "name": "mouse_drag",
          "description": "process で指定したプログラムの窓の中で、点から点へボタンを押したままカーソルを動かして離す（一覧のスワイプ、つまみの移動など）",
          "inputSchema": { "type": "object", "required": ["process", "x", "y", "to_x", "to_y"], "properties": {
              "process": process, "x": across("押す点"), "y": down("押す点"),
              "to_x": across("離す点"), "to_y": down("離す点"), "button": button } } },
        { "name": "mouse_wheel",
          "description": "process で指定したプログラムの窓の中の点で、マウスのホイールを回す",
          "inputSchema": { "type": "object", "required": ["process", "x", "y", "notches"], "properties": {
              "process": process, "x": across("ホイールを回す点"), "y": down("ホイールを回す点"),
              "notches": { "type": "integer", "minimum": -20, "maximum": 20,
                  "description": "回す段数（1〜20。負の数で下へスクロール）" } } } },
        { "name": "window_state",
          "description": "process で指定したプログラムのメインウィンドウの状態（存在・タイトル・PID・可視・最小化・最前面・クライアント領域の物理ピクセル矩形・Zオーダー上の他ウィンドウによる遮蔽の有無と一覧）を返す。窓が無いときは found: false で返す",
          "inputSchema": { "type": "object", "required": ["process"], "properties": {
              "process": process } } },
        { "name": "window_screenshot",
          "description": "process で指定したプログラムのメインウィンドウの表示領域（クライアント領域）をオンデマンド撮影する。管理者権限で動くプログラムや他ウィンドウの背後でも撮影でき、画像の正規化座標 (0..1, 0..1) は mouse_click 等の (x, y) と一致する。窓が無いと no_window、最小化時は window_minimized、表示領域が空だと empty_window で失敗する",
          "inputSchema": { "type": "object", "required": ["process"], "properties": {
              "process": process,
              "output": { "type": "string", "enum": ["inline", "file"],
                  "description": "返却形式。inline（既定）は画像とメタ情報を直接返し、file は一時フォルダへ保存してパスを返す" },
              "format": { "type": "string", "enum": ["png", "jpeg"],
                  "description": "画像形式（既定は png）" },
              "max_width": { "type": "integer",
                  "minimum": crate::window::MIN_RESIZE_WIDTH,
                  "maximum": crate::window::MAX_RESIZE_WIDTH,
                  "description": "縮小時の最大横幅ピクセル（64〜7680、アスペクト比を維持して縮小。省くと原寸）" } } } },
    ])
}

#[cfg(test)]
mod tests {
    use std::sync::{
        Arc,
        atomic::{AtomicU64, Ordering},
    };

    use axum::{
        body::{Body, to_bytes},
        http::{Request, StatusCode},
    };
    use serde_json::{Value, json};
    use tower::ServiceExt;

    use crate::{
        audio::fake::FakeAudio,
        config,
        launch::fake::FakeLauncher,
        mouse::{Motion, MouseButton, fake::FakePointer},
        server::{AppState, app},
        window::{
            CapturedFrame, OccludingWindow, Rect, WindowDetails, WindowError, WindowState,
            fake::FakeWindowInspector,
        },
    };

    const CONFIG: &str = "buttons:
  - id: ba
    label: BA
    type: app.launch
    target: launcher.exe
    process: BlueArchive.exe
  - id: hands
    label: Hands
    type: automation.hold
";

    fn state() -> (AppState, Arc<FakePointer>) {
        let pointer = Arc::new(FakePointer::default());
        let state = AppState::new(
            config::parse(CONFIG).unwrap(),
            Arc::new(FakeAudio::new(Vec::new(), None)),
        )
        .with_launcher(Arc::new(FakeLauncher::default()))
        .with_pointer(pointer.clone());
        (state, pointer)
    }

    /// Post `body` to `/mcp` as JSON, with an `Origin` when given.
    async fn post(state: AppState, origin: Option<&str>, body: String) -> (StatusCode, Value) {
        let mut request = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "application/json");
        if let Some(origin) = origin {
            request = request.header("origin", origin);
        }
        let response = app(state)
            .oneshot(request.body(Body::from(body)).unwrap())
            .await
            .unwrap();
        let status = response.status();
        let body = to_bytes(response.into_body(), usize::MAX).await.unwrap();
        (status, serde_json::from_slice(&body).unwrap_or(Value::Null))
    }

    async fn rpc(state: AppState, method: &str, params: Value) -> Value {
        let message = json!({ "jsonrpc": "2.0", "id": 7, "method": method, "params": params });
        let (status, body) = post(state, None, message.to_string()).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(body["id"], 7);
        body
    }

    /// A tool's answer: whether it failed, and its text read as JSON.
    async fn tool(state: AppState, name: &str, arguments: Value) -> (bool, Value) {
        let body = rpc(
            state,
            "tools/call",
            json!({ "name": name, "arguments": arguments }),
        )
        .await;
        let result = &body["result"];
        let text = result["content"][0]["text"].as_str().unwrap();
        (
            result["isError"].as_bool().unwrap(),
            serde_json::from_str(text).unwrap(),
        )
    }

    #[tokio::test]
    async fn a_client_is_greeted_with_a_version_it_asked_for_or_the_newest() {
        let (state, _) = state();
        let body = rpc(
            state.clone(),
            "initialize",
            json!({ "protocolVersion": "2025-03-26" }),
        )
        .await;
        assert_eq!(body["result"]["protocolVersion"], "2025-03-26");
        assert_eq!(body["result"]["serverInfo"]["name"], "windows-link");
        assert!(body["result"]["capabilities"]["tools"].is_object());
        let body = rpc(
            state,
            "initialize",
            json!({ "protocolVersion": "1999-01-01" }),
        )
        .await;
        assert_eq!(body["result"]["protocolVersion"], "2025-06-18");
    }

    #[tokio::test]
    async fn the_tools_are_listed_with_what_each_one_needs() {
        let (state, _) = state();
        let body = rpc(state, "tools/list", json!({})).await;
        let tools = body["result"]["tools"].as_array().unwrap();
        let needs = |name: &str| {
            let tool = tools.iter().find(|tool| tool["name"] == name).unwrap();
            assert!(!tool["description"].as_str().unwrap().is_empty(), "{name}");
            tool["inputSchema"]["required"].clone()
        };
        assert_eq!(needs("list_buttons"), Value::Null);
        assert_eq!(needs("mouse_click"), json!(["process", "x", "y"]));
        assert_eq!(
            needs("mouse_drag"),
            json!(["process", "x", "y", "to_x", "to_y"])
        );
        assert_eq!(
            needs("mouse_wheel"),
            json!(["process", "x", "y", "notches"])
        );
        assert_eq!(needs("window_state"), json!(["process"]));
        assert_eq!(needs("window_screenshot"), json!(["process"]));
        assert_eq!(tools.len(), 6);
    }

    #[tokio::test]
    async fn each_mouse_tool_does_what_its_api_request_does() {
        let (state, pointer) = state();
        let (failed, buttons) = tool(state.clone(), "list_buttons", json!({})).await;
        assert!(!failed);
        assert_eq!(buttons[0]["id"], "ba");

        let click = json!({ "process": "BlueArchive.exe", "x": 0.25, "y": 0.5, "button": "right" });
        let (failed, answer) = tool(state.clone(), "mouse_click", click).await;
        assert!(!failed);
        assert_eq!(answer, Value::Null, "the API answers 204 with nothing");
        let drag =
            json!({ "process": "BlueArchive.exe", "x": 0.5, "y": 0.8, "to_x": 0.5, "to_y": 0.2 });
        assert!(!tool(state.clone(), "mouse_drag", drag).await.0);
        // The caller names the program: one that no button of the configuration starts
        // is reached as well.
        let wheel = json!({ "process": "notepad.exe", "x": 0.5, "y": 0.5, "notches": -3 });
        assert!(!tool(state, "mouse_wheel", wheel).await.0);

        let done = pointer.done.lock().unwrap();
        assert_eq!(done.len(), 3);
        assert_eq!(done[0].process, "BlueArchive.exe");
        assert_eq!(
            done[0].motion,
            Motion::Click {
                button: MouseButton::Right,
                count: 1
            }
        );
        assert_eq!((done[0].x, done[0].y), (0.25, 0.5));
        assert_eq!(
            done[1].motion,
            Motion::Drag {
                to_x: 0.5,
                to_y: 0.2,
                button: MouseButton::Left
            }
        );
        assert_eq!(done[2].process, "notepad.exe");
        assert_eq!(done[2].motion, Motion::Wheel { notches: -3 });
    }

    #[tokio::test]
    async fn a_tool_fails_as_its_api_request_does() {
        let (state, pointer) = state();
        let click = json!({ "process": "BlueArchive.exe", "x": 0.5, "y": 0.5 });
        // While the user holds the PC, the mouse stays still.
        let pressed = app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/buttons/hands/press")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pressed.status(), StatusCode::OK);
        let (failed, answer) = tool(state.clone(), "mouse_click", click).await;
        assert!(failed);
        assert_eq!(answer["error"], "user_operating");
        assert!(pointer.done.lock().unwrap().is_empty());

        // Let go again: what follows fails for its own reason.
        let pressed = app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/buttons/hands/press")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pressed.status(), StatusCode::OK);

        let (failed, answer) = tool(
            state.clone(),
            "mouse_click",
            json!({ "process": "C:\\Games\\BlueArchive.exe", "x": 0.5, "y": 0.5 }),
        )
        .await;
        assert!(failed, "a program is named by its file name");
        assert_eq!(answer["error"], "invalid_click");

        // Without a program the API refuses the request, and says what is missing.
        let body = rpc(
            state.clone(),
            "tools/call",
            json!({ "name": "mouse_click", "arguments": { "x": 0.5, "y": 0.5 } }),
        )
        .await;
        assert_eq!(body["result"]["isError"], true);
        let text = body["result"]["content"][0]["text"].as_str().unwrap();
        assert!(text.contains("process"), "{text}");
        assert!(pointer.done.lock().unwrap().is_empty());

        let body = rpc(state.clone(), "tools/call", json!({ "name": "sleep" })).await;
        assert_eq!(body["error"]["code"], -32602, "no such tool");
        let body = rpc(state, "resources/list", json!({})).await;
        assert_eq!(body["error"]["code"], -32601);
    }

    #[tokio::test]
    async fn a_notification_is_taken_without_an_answer() {
        let (state, _) = state();
        let message = json!({ "jsonrpc": "2.0", "method": "notifications/initialized" });
        let (status, body) = post(state.clone(), None, message.to_string()).await;
        assert_eq!(status, StatusCode::ACCEPTED);
        assert_eq!(body, Value::Null);
        let (status, body) = post(state, None, "not json".into()).await;
        assert_eq!(status, StatusCode::BAD_REQUEST);
        assert_eq!(body["error"]["code"], -32700);
    }

    /// A page of another web site cannot have the mouse used: a browser sends where the
    /// page is from, and sends anything but JSON without asking first.
    #[tokio::test]
    async fn a_web_page_of_another_site_cannot_use_the_tools() {
        let (state, pointer) = state();
        let click = json!({ "jsonrpc": "2.0", "id": 1, "method": "tools/call", "params": {
            "name": "mouse_click",
            "arguments": { "process": "BlueArchive.exe", "x": 0.5, "y": 0.5 } } })
        .to_string();
        let (status, _) = post(state.clone(), Some("https://example.com"), click.clone()).await;
        assert_eq!(status, StatusCode::FORBIDDEN);

        let form = Request::builder()
            .method("POST")
            .uri("/mcp")
            .header("content-type", "text/plain")
            .body(Body::from(click.clone()))
            .unwrap();
        let response = app(state.clone()).oneshot(form).await.unwrap();
        assert_eq!(response.status(), StatusCode::UNSUPPORTED_MEDIA_TYPE);
        assert!(pointer.done.lock().unwrap().is_empty());

        // The panel's own page, and a client that is no browser, are let through.
        let (status, _) = post(state.clone(), Some("http://tauri.localhost"), click.clone()).await;
        assert_eq!(status, StatusCode::OK);
        let (status, _) = post(state, None, click).await;
        assert_eq!(status, StatusCode::OK);
        assert_eq!(pointer.done.lock().unwrap().len(), 2);
    }

    fn test_screenshot_dir() -> std::path::PathBuf {
        static SEQ: AtomicU64 = AtomicU64::new(1);
        std::env::temp_dir().join(format!(
            "windows-link-mcp-tests-{}-{}",
            std::process::id(),
            SEQ.fetch_add(1, Ordering::Relaxed)
        ))
    }

    #[tokio::test]
    async fn window_state_reports_geometry_occlusion_and_absent_or_minimized() {
        let inspector = Arc::new(FakeWindowInspector::default());
        let cover = Rect {
            x: 300,
            y: 200,
            width: 400,
            height: 200,
        };
        inspector.set_state(
            "BlueArchive.exe",
            Ok(WindowState::found(
                "BlueArchive.exe".into(),
                WindowDetails {
                    title: "Blue Archive".into(),
                    pid: 4242,
                    visible: true,
                    minimized: false,
                    in_front: false,
                    client_rect: Some(Rect {
                        x: 100,
                        y: 50,
                        width: 1920,
                        height: 1080,
                    }),
                    occluding_windows: vec![OccludingWindow {
                        title: "Confirm".into(),
                        process: "launcher.exe".into(),
                        pid: 99,
                        rect: cover,
                        overlap_rect: cover,
                    }],
                },
            )),
        );
        inspector.set_state(
            "notepad.exe",
            Ok(WindowState::found(
                "notepad.exe".into(),
                WindowDetails {
                    title: "Untitled - Notepad".into(),
                    pid: 777,
                    visible: true,
                    minimized: true,
                    in_front: false,
                    client_rect: None,
                    occluding_windows: Vec::new(),
                },
            )),
        );

        let state = state().0.with_window_inspector(inspector);

        let (failed, body) = tool(
            state.clone(),
            "window_state",
            json!({ "process": "BlueArchive.exe" }),
        )
        .await;
        assert!(!failed);
        assert_eq!(body["found"], true);
        assert_eq!(body["title"], "Blue Archive");
        assert_eq!(body["pid"], 4242);
        assert_eq!(body["visible"], true);
        assert_eq!(body["minimized"], false);
        assert_eq!(body["in_front"], false);
        assert_eq!(
            body["client_rect"],
            json!({ "x": 100, "y": 50, "width": 1920, "height": 1080 })
        );
        assert_eq!(body["occluded"], true);
        assert_eq!(body["occluding_windows"][0]["process"], "launcher.exe");

        // Minimized window reports minimized: true without crashing.
        let (failed, body) = tool(
            state.clone(),
            "window_state",
            json!({ "process": "notepad.exe" }),
        )
        .await;
        assert!(!failed);
        assert_eq!(body["found"], true);
        assert_eq!(body["minimized"], true);
        assert_eq!(body["client_rect"], Value::Null);

        // Absent window reports found: false without crashing.
        let (failed, body) = tool(
            state.clone(),
            "window_state",
            json!({ "process": "missing.exe" }),
        )
        .await;
        assert!(!failed);
        assert_eq!(body["found"], false);
        assert_eq!(body["occluded"], false);
        assert_eq!(body["occluding_windows"], json!([]));

        // Full path in process is rejected with a structured error.
        let (failed, body) = tool(
            state,
            "window_state",
            json!({ "process": "C:\\Windows\\notepad.exe" }),
        )
        .await;
        assert!(failed);
        assert_eq!(body["error"], "invalid_window_state");
    }

    #[tokio::test]
    async fn window_screenshot_returns_inline_image_and_file_outputs() {
        let dir = test_screenshot_dir();
        let _ = std::fs::remove_dir_all(&dir);

        let inspector = Arc::new(FakeWindowInspector::default());
        let mut rgb = Vec::with_capacity(160 * 80 * 3);
        for y in 0..80u8 {
            for x in 0..160u8 {
                rgb.extend_from_slice(&[x, y, 200]);
            }
        }
        inspector.set_capture(
            "BlueArchive.exe",
            Ok(CapturedFrame {
                width: 160,
                height: 80,
                rgb,
                client_rect: Rect {
                    x: 20,
                    y: 40,
                    width: 160,
                    height: 80,
                },
            }),
        );
        let (base, _) = state();
        let state = base
            .with_window_inspector(inspector)
            .with_screenshot_dir(dir.clone());

        // Default inline PNG returns MCP image content + metadata text without duplicating base64.
        let body = rpc(
            state.clone(),
            "tools/call",
            json!({
                "name": "window_screenshot",
                "arguments": { "process": "BlueArchive.exe" }
            }),
        )
        .await;
        let result = &body["result"];
        assert_eq!(result["isError"], false);
        let content = result["content"].as_array().unwrap();
        assert_eq!(content.len(), 2);
        assert_eq!(content[0]["type"], "image");
        assert_eq!(content[0]["mimeType"], "image/png");
        assert!(!content[0]["data"].as_str().unwrap().is_empty());
        assert_eq!(content[1]["type"], "text");
        let meta: Value = serde_json::from_str(content[1]["text"].as_str().unwrap()).unwrap();
        assert_eq!(meta["output"], "inline");
        assert_eq!(meta["format"], "png");
        assert_eq!(meta["width"], 160);
        assert_eq!(meta["height"], 80);
        assert_eq!(
            meta["client_rect"],
            json!({ "x": 20, "y": 40, "width": 160, "height": 80 })
        );
        assert!(
            meta.get("data").is_none(),
            "base64 data is not duplicated in text metadata"
        );

        // Inline JPEG with max_width downscaling.
        let body = rpc(
            state.clone(),
            "tools/call",
            json!({
                "name": "window_screenshot",
                "arguments": {
                    "process": "BlueArchive.exe",
                    "format": "jpeg",
                    "max_width": 80
                }
            }),
        )
        .await;
        let content = body["result"]["content"].as_array().unwrap();
        assert_eq!(content[0]["mimeType"], "image/jpeg");
        let meta: Value = serde_json::from_str(content[1]["text"].as_str().unwrap()).unwrap();
        assert_eq!(meta["width"], 80);
        assert_eq!(meta["height"], 40);
        assert_eq!(meta["original_width"], 160);
        assert_eq!(meta["original_height"], 80);

        // File output saves inside the configured temp directory and returns its path.
        let (failed, meta) = tool(
            state,
            "window_screenshot",
            json!({
                "process": "BlueArchive.exe",
                "output": "file",
                "format": "png"
            }),
        )
        .await;
        assert!(!failed);
        assert_eq!(meta["output"], "file");
        let saved = std::path::PathBuf::from(meta["path"].as_str().unwrap());
        assert_eq!(saved.parent(), Some(dir.as_path()));
        let bytes = std::fs::read(&saved).unwrap();
        assert!(bytes.starts_with(b"\x89PNG\r\n\x1a\n"));

        let _ = std::fs::remove_dir_all(&dir);
    }

    #[tokio::test]
    async fn window_screenshot_returns_structured_errors_for_missing_minimized_and_invalid() {
        let inspector = Arc::new(FakeWindowInspector::default());
        inspector.set_capture("minimized.exe", Err(WindowError::Minimized));
        inspector.set_capture("empty.exe", Err(WindowError::EmptyWindow));
        let (base, _) = state();
        let state = base.with_window_inspector(inspector);

        let (failed, body) = tool(
            state.clone(),
            "window_screenshot",
            json!({ "process": "missing.exe" }),
        )
        .await;
        assert!(failed);
        assert_eq!(body["error"], "no_window");

        let (failed, body) = tool(
            state.clone(),
            "window_screenshot",
            json!({ "process": "minimized.exe" }),
        )
        .await;
        assert!(failed);
        assert_eq!(body["error"], "window_minimized");

        let (failed, body) = tool(
            state.clone(),
            "window_screenshot",
            json!({ "process": "empty.exe" }),
        )
        .await;
        assert!(failed);
        assert_eq!(body["error"], "empty_window");

        let (failed, body) = tool(
            state.clone(),
            "window_screenshot",
            json!({ "process": "BlueArchive.exe", "max_width": 32 }),
        )
        .await;
        assert!(failed);
        assert_eq!(body["error"], "invalid_screenshot");

        // Even while automation.hold is active, read-only window inspection still works.
        let pressed = app(state.clone())
            .oneshot(
                Request::builder()
                    .method("POST")
                    .uri("/buttons/hands/press")
                    .body(Body::empty())
                    .unwrap(),
            )
            .await
            .unwrap();
        assert_eq!(pressed.status(), StatusCode::OK);
        let (failed, body) = tool(state, "window_state", json!({ "process": "missing.exe" })).await;
        assert!(!failed);
        assert_eq!(body["found"], false);
    }
}
