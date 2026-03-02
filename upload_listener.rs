/**
 * install_server — local HTTP server for direct app installs from the CLI/build scripts.
 *
 * Listens on 127.0.0.1:44280. Build scripts POST to /install with
 * { name, html } and the server emits apogee://install-app into the main window,
 * which useTauriBridge picks up and forwards to shell.uploadApp().
 *
 * Intentionally minimal — no external HTTP framework, same raw TCP pattern
 * as inference.rs.
 */
 use crate::error::{AppError, AppResult};
 use serde::Deserialize;
 use serde_json::{json, Value};
 use std::io::{Read, Write};
 use std::net::{TcpListener, TcpStream};
 use std::sync::atomic::{AtomicBool, Ordering};
 use std::time::Duration;
 use tauri::Emitter;
 
 const INSTALL_SERVER_HOST: &str = "127.0.0.1";
 const INSTALL_SERVER_PORT: u16 = 44280;
 /// 20 MB — large apps with bundled assets can be several MB.
 const INSTALL_MAX_REQUEST_BYTES: usize = 20 * 1024 * 1024;
 
 static INSTALL_SERVER_STARTED: AtomicBool = AtomicBool::new(false);
 
 // ── HTTP helpers ────────────────────────────────────────────────────────────
 
 fn status_text(code: u16) -> &'static str {
     match code {
         200 => "OK",
         400 => "Bad Request",
         404 => "Not Found",
         405 => "Method Not Allowed",
         500 => "Internal Server Error",
         _ => "OK",
     }
 }
 
 fn write_json_response(stream: &mut TcpStream, status: u16, payload: &Value) {
     let body = match serde_json::to_vec(payload) {
         Ok(b) => b,
         Err(_) => return,
     };
     let headers = format!(
         "HTTP/1.1 {status} {}\r\nContent-Type: application/json; charset=utf-8\r\nContent-Length: {}\r\nConnection: close\r\nAccess-Control-Allow-Origin: *\r\nAccess-Control-Allow-Methods: POST,OPTIONS\r\nAccess-Control-Allow-Headers: Content-Type\r\n\r\n",
         status_text(status),
         body.len()
     );
     let _ = stream.write_all(headers.as_bytes());
     let _ = stream.write_all(&body);
     let _ = stream.flush();
 }
 
 fn write_cors_preflight(stream: &mut TcpStream) {
     let response = concat!(
         "HTTP/1.1 204 No Content\r\n",
         "Access-Control-Allow-Origin: *\r\n",
         "Access-Control-Allow-Methods: POST,OPTIONS\r\n",
         "Access-Control-Allow-Headers: Content-Type\r\n",
         "Content-Length: 0\r\n",
         "Connection: close\r\n",
         "\r\n",
     );
     let _ = stream.write_all(response.as_bytes());
     let _ = stream.flush();
 }
 
 struct ParsedRequest {
     method: String,
     path: String,
     body: Vec<u8>,
 }
 
 fn parse_request(stream: &mut TcpStream) -> AppResult<ParsedRequest> {
     let _ = stream.set_read_timeout(Some(Duration::from_secs(10)));
     let mut buffer: Vec<u8> = Vec::with_capacity(8192);
     let mut header_end: Option<usize> = None;
     let mut chunk = [0_u8; 8192];
 
     while header_end.is_none() {
         let n = stream
             .read(&mut chunk)
             .map_err(|e| AppError::Custom(format!("install_server: read error: {e}")))?;
         if n == 0 {
             break;
         }
         buffer.extend_from_slice(&chunk[..n]);
         if buffer.len() > INSTALL_MAX_REQUEST_BYTES {
             return Err(AppError::Custom("Request too large".to_string()));
         }
         // Find \r\n\r\n
         if buffer.len() >= 4 {
             for i in 0..=(buffer.len() - 4) {
                 if &buffer[i..i + 4] == b"\r\n\r\n" {
                     header_end = Some(i);
                     break;
                 }
             }
         }
     }
 
     let header_end =
         header_end.ok_or_else(|| AppError::Custom("Malformed HTTP request".to_string()))?;
     let header_text = String::from_utf8_lossy(&buffer[..header_end]);
     let mut lines = header_text.lines();
     let request_line = lines
         .next()
         .ok_or_else(|| AppError::Custom("Missing request line".to_string()))?;
     let mut parts = request_line.split_whitespace();
     let method = parts
         .next()
         .ok_or_else(|| AppError::Custom("Missing method".to_string()))?
         .to_string();
     let raw_path = parts
         .next()
         .ok_or_else(|| AppError::Custom("Missing path".to_string()))?;
     let path = raw_path.split('?').next().unwrap_or(raw_path).to_string();
 
     let mut content_length: usize = 0;
     for line in lines {
         if let Some((k, v)) = line.split_once(':') {
             if k.trim().eq_ignore_ascii_case("content-length") {
                 content_length = v.trim().parse().unwrap_or(0);
             }
         }
     }
 
     if content_length > INSTALL_MAX_REQUEST_BYTES {
         return Err(AppError::Custom("Request body too large".to_string()));
     }
 
     let body_start = header_end + 4;
     let total_needed = body_start.saturating_add(content_length);
     while buffer.len() < total_needed {
         let n = stream
             .read(&mut chunk)
             .map_err(|e| AppError::Custom(format!("install_server: body read error: {e}")))?;
         if n == 0 {
             break;
         }
         buffer.extend_from_slice(&chunk[..n]);
         if buffer.len() > INSTALL_MAX_REQUEST_BYTES {
             return Err(AppError::Custom("Request body too large".to_string()));
         }
     }
 
     let body = if content_length == 0 {
         Vec::new()
     } else if buffer.len() >= total_needed {
         buffer[body_start..total_needed].to_vec()
     } else {
         return Err(AppError::Custom("Truncated request body".to_string()));
     };
 
     Ok(ParsedRequest { method, path, body })
 }
 
 // ── Request handler ─────────────────────────────────────────────────────────
 
 #[derive(Deserialize)]
 struct InstallPayload {
     name: String,
     html: String,
     #[serde(default)]
     description: Option<String>,
     #[serde(default)]
     icon: Option<String>,
     #[serde(default)]
     color: Option<String>,
 }
 
 fn handle_client(app: &tauri::AppHandle, mut stream: TcpStream) {
     let request = match parse_request(&mut stream) {
         Ok(r) => r,
         Err(e) => {
             write_json_response(&mut stream, 400, &json!({ "ok": false, "error": e.to_string() }));
             return;
         }
     };
 
     // CORS preflight
     if request.method.eq_ignore_ascii_case("OPTIONS") {
         write_cors_preflight(&mut stream);
         return;
     }
 
     if !request.method.eq_ignore_ascii_case("POST") {
         write_json_response(
             &mut stream,
             405,
             &json!({ "ok": false, "error": "Method not allowed" }),
         );
         return;
     }
 
     if request.path != "/install" {
         write_json_response(
             &mut stream,
             404,
             &json!({ "ok": false, "error": "Not found" }),
         );
         return;
     }
 
     let payload: InstallPayload = match serde_json::from_slice(&request.body) {
         Ok(p) => p,
         Err(e) => {
             write_json_response(
                 &mut stream,
                 400,
                 &json!({ "ok": false, "error": format!("Invalid JSON: {e}") }),
             );
             return;
         }
     };
 
     if payload.name.trim().is_empty() {
         write_json_response(
             &mut stream,
             400,
             &json!({ "ok": false, "error": "name is required" }),
         );
         return;
     }
     if payload.html.trim().is_empty() {
         write_json_response(
             &mut stream,
             400,
             &json!({ "ok": false, "error": "html is required" }),
         );
         return;
     }
 
     let event_payload = json!({
         "name": payload.name,
         "html": payload.html,
         "description": payload.description,
         "icon": payload.icon,
         "color": payload.color,
     });
 
     match app.emit_to("main", "apogee://install-app", &event_payload) {
         Ok(_) => {
             eprintln!(
                 "[install_server] Installed app '{}' ({} bytes)",
                 payload.name,
                 payload.html.len()
             );
             write_json_response(&mut stream, 200, &json!({ "ok": true }));
         }
         Err(e) => {
             eprintln!("[install_server] emit_to failed: {e}");
             write_json_response(
                 &mut stream,
                 500,
                 &json!({ "ok": false, "error": format!("Failed to notify shell: {e}") }),
             );
         }
     }
 }
 
 // ── Server loop ──────────────────────────────────────────────────────────────
 
 fn run_server(listener: TcpListener, app: tauri::AppHandle) {
     loop {
         match listener.accept() {
             Ok((stream, _addr)) => {
                 let app_handle = app.clone();
                 std::thread::spawn(move || handle_client(&app_handle, stream));
             }
             Err(e) if e.kind() == std::io::ErrorKind::WouldBlock => {
                 std::thread::sleep(Duration::from_millis(20));
             }
             Err(e) => {
                 eprintln!("[install_server] Accept error: {e}");
                 std::thread::sleep(Duration::from_millis(100));
             }
         }
     }
 }
 
 pub fn start(app: tauri::AppHandle) {
     if INSTALL_SERVER_STARTED.swap(true, Ordering::SeqCst) {
         return;
     }
 
     let addr = format!("{INSTALL_SERVER_HOST}:{INSTALL_SERVER_PORT}");
     let listener = match TcpListener::bind(&addr) {
         Ok(l) => l,
         Err(e) => {
             eprintln!("[install_server] Failed to bind {addr}: {e}");
             INSTALL_SERVER_STARTED.store(false, Ordering::SeqCst);
             return;
         }
     };
 
     if let Err(e) = listener.set_nonblocking(true) {
         eprintln!("[install_server] set_nonblocking failed: {e}");
         INSTALL_SERVER_STARTED.store(false, Ordering::SeqCst);
         return;
     }
 
     eprintln!("[install_server] Listening on {addr}");
     std::thread::spawn(move || run_server(listener, app));
 }
 