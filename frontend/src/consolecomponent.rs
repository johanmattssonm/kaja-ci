use crate::rest::{Action, ActionResponse};

use super::color;
use futures_channel::mpsc;
use futures_util::{SinkExt, StreamExt};
use gloo_net::websocket::{Message, futures::WebSocket};
use kaja_web::prelude::*;
use regex::Regex;
use serde::Deserialize;
use std::{cell::Cell, fmt::format, sync::LazyLock};
use wasm_bindgen::{JsCast, JsValue, prelude::Closure};
use wasm_bindgen_futures::{JsFuture, spawn_local};

static ANSI_CSI_RE: LazyLock<Regex> =
    LazyLock::new(|| Regex::new(r"\x1B\[[0-?]*[ -/]*[@-~]").expect("valid ANSI CSI regex"));

#[component("console-component")]
struct Console {
    #[attribute]
    project: String,

    #[attribute]
    custom_label: String,

    #[attribute]
    file: String,

    #[attribute]
    log_action: String,

    #[attribute("log-all")]
    log_all: bool,

    #[attribute]
    action: String,

    #[attribute]
    connect: String,

    #[attribute]
    task_key: String,

    #[attribute]
    has_connected: bool,

    #[attribute]
    command: String,

    #[attribute]
    branch: String,

    #[attribute]
    latest_commit: String,

    #[attribute]
    latest_built_commit: String,

    #[attribute]
    clone_target: String,

    #[attribute]
    auto_connect: bool,

    // internal render state for terminal, not an attribute
    ansi_render_state: Option<color::AnsiRenderState>,
}

impl Component for ConsoleComponent {
    fn connected(&self) {
        let id = self.get_id();
        let action: String = self.get_attribute("action").unwrap_or_default();
        let project: String = self
            .get_attribute::<String>("project")
            .unwrap_or_default()
            .replace('\\', "/");
        let file: String = self.get_attribute("file").unwrap_or_default();
        let log_action: String = self.get_attribute("log_action").unwrap_or_default();

        self.render();
        focus_console_output(&id);

        if action == "terminal" {
            ensure_abort_on_exit_handlers();
        }

        if action.is_empty() {
            return;
        }

        if action == "history-log" || action == "Log" {
            if project.is_empty() && file.is_empty() {
                return;
            }

            setup_log_output_shortcuts(&id);

            if action == "Log"
                && self
                    .get_attribute_string("auto_connect")
                    .unwrap_or_default()
                    == "true"
            {
                spawn_local(attach_running_log(id, project, file, log_action));
                return;
            }

            load_latest_raw_log(id, project, file, log_action);
            return;
        }

        if project.is_empty() {
            return;
        }

        if self.get_attribute_string("auto_start").unwrap_or_default() == "true" {
            spawn_local(connect_to_task(id, project));
        }
    }

    fn disconnected(&self) {
        let action: String = self.get_attribute("action").unwrap_or_default();

        if action != "terminal" {
            return;
        }

        let task_key: String = self.get_attribute("task_key").unwrap_or_default();

        if task_key.is_empty() {
            return;
        }

        if abort_task_with_beacon(Some(task_key.as_str()), None) {
            return;
        }

        spawn_local(async move {
            if abort_task(Some(task_key.as_str()), None).await.is_err() {
                gloo::console::error!("Failed to abort task on console disconnect.", task_key);
            }
        });
    }

    fn attribute_changed(&self, name: &str, _old_value: &str, new_value: &str) {
        if name == "task_key" {
            self.render();
            focus_console_output(&self.get_id());
            return;
        }

        if name == "connect" {
            self.handle_connect(new_value);
        }
    }
}

fn focus_console_output(component_id: &str) {
    let Some(element) = get_element_by_id(&format!("{}-output", component_id)) else {
        return;
    };

    let Ok(output) = element.dyn_into::<web_sys::HtmlElement>() else {
        return;
    };

    let _ = output.focus();
}

impl ConsoleComponent {
    fn handle_connect(&self, new_value: &str) {
        let component_id = self.get_id();

        if new_value.is_empty() {
            return;
        }

        let has_connected: bool = self.get_attribute("has_connected").unwrap_or(false);

        if !has_connected {
            let output_id = format!("{}-output", component_id);
            self.with_mut(|context| {
                context.ansi_render_state = None;
            });

            if let Some(output) = get_element_by_id(output_id.as_str()) {
                output.set_class_name("terminal-output");
                output.set_inner_html("");
            }
        }

        let task_key = new_value.to_string();
        let project: String = self
            .get_attribute::<String>("project")
            .unwrap_or_default()
            .replace('\\', "/");

        if let Some(component) = get_element_by_id(component_id.as_str()) {
            let action = status_action_label(&component);
            try_inner_text("#status", format!("Running {action} ...").as_str());
        }

        let connection_id = js_sys::Date::now().to_string();

        if let Some(component) = get_element_by_id(component_id.as_str()) {
            let _ = component.set_attribute("connection_id", connection_id.as_str());
        }

        let log_all: bool = self.get_attribute("log-all").unwrap_or_default();

        spawn_local(async move {
            connect_console_view(component_id, task_key, project, connection_id, log_all).await;
        });
    }

    fn render(&self) {
        let id = self.get_id();
        let element = match get_element_by_id(&id) {
            Some(element) => element,
            None => {
                gloo::console::error!("No root element for build component");
                return;
            }
        };

        let output_id = format!("{}-output", id);
        let existing_output = get_element_by_id(output_id.as_str())
            .map(|output| (output.inner_html(), output.class_name()));

        let project: String = self
            .get_attribute::<String>("project")
            .unwrap_or_default()
            .replace('\\', "/");

        let action: String = self.get_attribute("action").unwrap_or_default();
        let task_key: String = self.get_attribute("task_key").unwrap_or_default();
        let has_connected: bool = self.get_attribute("has_connected").unwrap_or(false);
        let branch: String = self.get_attribute("branch").unwrap_or_default();
        let latest_commit: String = self.get_attribute("latest_commit").unwrap_or_default();
        let latest_built_commit: String = self
            .get_attribute("latest_built_commit")
            .unwrap_or_default();

        let custom_label: String = self.get_attribute("custom_label").unwrap_or_default();
        let command: String = self.get_attribute("command").unwrap_or_default();
        let show_connect_button = action == "terminal" && task_key.is_empty() && !has_connected;
        let preserve_previous_output = action == "terminal" && has_connected;

        if !preserve_previous_output {
            self.with_mut(|context| {
                context.ansi_render_state = None;
            });
        }
        element.set_inner_html("");

        let output_class = if show_connect_button {
            "terminal-output terminal-output--waiting"
        } else {
            "terminal-output"
        };

        let content = html! {{
            <h1 id="status">
                Task: $(action)
            </h1>

            <p>Project Folder: $(project) $(branch)</p>
            <rust>
                if !latest_commit.trim().is_empty() {
                    <markup>
                        <p>Latest Commit: $(latest_commit)</p>
                    </markup>
                }

                if !latest_built_commit.trim().is_empty() {
                    <markup>
                        <p>Latest Built Commit: $(latest_built_commit)</p>
                    </markup>
                }

                if action != "Log" && action != "history-log" {
                    <markup>
                        <p>Task: $(action)</p>
                    </markup>
                }
            </rust>

            <rust>
                if action != "Log" {
                    <markup>
                        <button
                            href="#"
                            data-project="$(project)"
                            data-action="$(custom_label)"
                            data-command="$(command)"
                            onclick="startTaskWithCommand(this.dataset.project, this.dataset.action, this.dataset.command)">
                                Run
                        </button>
                    </markup>
                }

                if action != "Log" || !task_key.is_empty() {
                    <markup>
                        <button
                            data-project="$(project)"
                            onclick="abort(this.dataset.project)">
                                Abort
                        </button>
                    </markup>
                }
            </rust>

            <pre id="$(id)-output" class="$(output_class)" tabindex="0"></pre>

            <rust>
                if action == "history-log" || action == "Log" {
                    <markup>
                        <p><a href="#" onclick="exportLogPlainText(); return false;">Export as plain text</a></p>
                    </markup>
                }
            </rust>
            <p>Copy: Ctrl+Shift C</p>
            <p>Paste: Ctrl+Shift V</p>
        }};

        element.set_inner_html(content.as_str());

        if preserve_previous_output {
            if let Some((html, class_name)) = existing_output {
                if let Some(output) = get_element_by_id(output_id.as_str()) {
                    output.set_inner_html(html.as_str());

                    if class_name.is_empty() {
                        output.set_class_name("terminal-output");
                    } else {
                        output.set_class_name(class_name.as_str());
                    }
                }
            }
        }
    }
}

fn url_encode(value: &str) -> String {
    js_sys::encode_uri_component(value).into()
}

fn load_latest_raw_log(component_id: String, project: String, file: String, log_action: String) {
    spawn_local(async move {
        let endpoint = if !file.is_empty() {
            if log_action.trim().is_empty() {
                format!("/log/raw?file={}", url_encode(file.as_str()))
            } else {
                format!(
                    "/log/raw?file={}&action={}",
                    url_encode(file.as_str()),
                    url_encode(log_action.as_str())
                )
            }
        } else if !project.is_empty() {
            if log_action.trim().is_empty() {
                format!("/log/raw?project={}", url_encode(project.as_str()))
            } else {
                format!(
                    "/log/raw?project={}&action={}",
                    url_encode(project.as_str()),
                    url_encode(log_action.as_str())
                )
            }
        } else {
            try_inner_text("#status", "No project or log file selected.");
            return;
        };

        let response = match gloo_net::http::Request::get(endpoint.as_str()).send().await {
            Ok(response) => response,
            Err(_) => {
                try_inner_text("#status", "Failed to load log output.");
                return;
            }
        };

        if !response.ok() {
            try_inner_text("#status", "No log history found.");
            return;
        }

        let output = match response.text().await {
            Ok(output) => output,
            Err(_) => {
                try_inner_text("#status", "Failed to parse log output.");
                return;
            }
        };

        let output_id = format!("{}-output", component_id);

        if let Some(element) = get_element_by_id(output_id.as_str()) {
            element.set_class_name("terminal-output");

            if let Some(component) = ConsoleComponent::get_component(component_id.as_str()) {
                let rendered = {
                    let mut context = component.borrow_mut();
                    context.ansi_render_state = None;
                    color::append_ansi_chunk(&mut context.ansi_render_state, output.as_str(), None)
                };

                element.set_inner_html(rendered.as_str());
                element.set_scroll_top(element.scroll_height());
            } else {
                element.set_text_content(Some(output.as_str()));
                element.set_scroll_top(element.scroll_height());
            }
        }

        try_inner_text("#status", "Log Output");
    });
}

fn abort_endpoint(task_key: Option<&str>, project: Option<&str>) -> Option<String> {
    let mut query = Vec::new();

    if let Some(task_key) = task_key.filter(|value| !value.is_empty()) {
        query.push(format!("task_key={}", url_encode(task_key)));
    }

    if let Some(project) = project.filter(|value| !value.is_empty()) {
        query.push(format!("project={}", url_encode(project)));
    }

    if query.is_empty() {
        return None;
    }

    Some(format!("/abort?{}", query.join("&")))
}

fn abort_task_with_beacon(task_key: Option<&str>, project: Option<&str>) -> bool {
    let Some(endpoint) = abort_endpoint(task_key, project) else {
        return false;
    };

    let Some(window) = web_sys::window() else {
        return false;
    };

    window
        .navigator()
        .send_beacon(endpoint.as_str())
        .unwrap_or(false)
}

fn abort_console_task_with_beacon() -> bool {
    let task_key = get_attribute("console-component", "task_key");

    match task_key {
        Some(task_key) => abort_task_with_beacon(Some(task_key.as_str()), None),
        None => false,
    }
}

#[callback("abortConsoleTaskOnExit")]
fn abort_console_task_on_exit(_event: web_sys::Event) {
    let _ = abort_console_task_with_beacon();
}

fn ensure_abort_on_exit_handlers() {
    let Some(window) = web_sys::window() else {
        return;
    };

    let Some(abort_on_exit) = get_callback("abortConsoleTaskOnExit") else {
        gloo::console::error!("Missing abortConsoleTaskOnExit callback.");
        return;
    };

    let _ = window.remove_event_listener_with_callback("pagehide", &abort_on_exit);
    let _ = window.remove_event_listener_with_callback("beforeunload", &abort_on_exit);

    let pagehide = window
        .add_event_listener_with_callback("pagehide", &abort_on_exit)
        .is_ok();

    let beforeunload = window
        .add_event_listener_with_callback("beforeunload", &abort_on_exit)
        .is_ok();

    if !pagehide && !beforeunload {
        gloo::console::error!("Failed to register abort handlers for page exit.");
    }
}

async fn abort_task(
    task_key: Option<&str>,
    project: Option<&str>,
) -> std::result::Result<AbortReason, String> {
    let Some(endpoint) = abort_endpoint(task_key, project) else {
        return Ok(AbortReason::NoTaskKey);
    };

    let response = gloo_net::http::Request::post(endpoint.as_str())
        .send()
        .await
        .map_err(|_| "Failed to send abort request.".to_string())?;

    let response_ok = response.ok();

    let payload: AbortResponse = response
        .json()
        .await
        .map_err(|_| "Failed to parse abort response.".to_string())?;

    if !response_ok || !payload.ok {
        return Err(payload
            .message
            .unwrap_or_else(|| "Abort failed.".to_string()));
    }

    Ok(payload.reason.unwrap_or(AbortReason::Aborted))
}

fn console_task_has_exited() -> bool {
    get_element("console-component")
        .and_then(|component| component.get_attribute("task_exited"))
        .is_some_and(|value| value == "true")
}

#[callback("abort")]
async fn abort_current_task(project: String) {
    if console_task_has_exited() {
        return;
    }

    let task_key: Option<String> =
        get_element("console-component").and_then(|component| component.get_attribute("task_key"));

    let task_key = task_key.filter(|value| !value.is_empty());

    let abort_result = if let Some(task_key) = task_key {
        abort_task(Some(task_key.as_str()), None).await
    } else {
        abort_task(None, Some(project.as_str())).await
    };
}

#[derive(Deserialize)]
#[serde(rename_all = "snake_case")]
enum AbortReason {
    Aborted,
    TaskNotFound,
    NotRunning,
    AlreadyExited,
    NoTaskKey,
    InternalError,
    Internal,
}

#[derive(Deserialize)]
struct AbortResponse {
    ok: bool,
    reason: Option<AbortReason>,
    message: Option<String>,
}

#[derive(Deserialize)]
struct RunTaskResponse {
    ok: bool,
    already_running_task: bool,
    task: Option<String>,
    message: Option<String>,
}

async fn start_task(project: &str, action: &str, command: Option<&str>) -> Option<String> {
    log!(
        "start task in",
        project,
        "action",
        action,
        "command",
        command
    );

    let mut endpoint = format!(
        "/run?project={}&task_key={}",
        url_encode(project),
        url_encode(action)
    );

    if let Some(command) = command.filter(|value| !value.is_empty()) {
        endpoint.push_str("&command=");
        endpoint.push_str(url_encode(command).as_str());
    }

    let response = match gloo_net::http::Request::post(endpoint.as_str())
        .send()
        .await
    {
        Ok(response) => response,
        Err(_) => {
            try_inner_text("#status", "Failed to start task");
            return None;
        }
    };

    log!("task post done");

    let body = match response.text().await {
        Ok(body) => body,
        Err(_) => {
            try_inner_text("#status", "Invalid /run response");
            return None;
        }
    };

    let payload: RunTaskResponse = match serde_json::from_str(body.as_str()) {
        Ok(payload) => payload,
        Err(err) => {
            gloo::console::error!("Invalid /run response", format!("{err:?}"));
            return None;
        }
    };

    if payload.already_running_task {
        try_inner_text("#status", "There is already a task running.");
        return None;
    }

    if payload.ok {
        if let Some(task) = payload.task {
            return Some(task);
        }

        error!("Missing task key in /run response");
        return None;
    }

    if let Some(message) = payload.message {
        if let Some(running_task_key) = payload.task {
            log!("render_running_task_status");
            render_running_task_status(message.as_str(), running_task_key.as_str(), project);
        } else {
            try_inner_text("#status", message.as_str());
        }
    } else {
        try_inner_text("#status", "Failed to start task");
    }

    None
}

fn render_running_task_status(_message: &str, running_task_key: &str, project: &str) {
    let Some(status) = get_element("#status") else {
        return;
    };

    let href = task_href(running_task_key, project);
    let content = html! {{
        There is already a task running.
    }};

    status.set_inner_html(content.as_str());
}

fn task_href(task_key: &str, project: &str) -> String {
    let action = task_key
        .split_once('-')
        .map(|(action, _)| action)
        .unwrap_or(task_key);
    let project = url_encode(project);

    match action {
        "clean" => format!("/clean?project={project}"),
        "terminal" => format!("/terminal?project={project}"),
        custom => format!(
            "/run-task?project={project}&custom_label={}",
            url_encode(custom)
        ),
    }
}

#[callback("exportLogPlainText")]
fn export_log_plain_text() {
    let Some(console) = get_element("console-component") else {
        error!("No console component found.");
        return;
    };

    let component_id = console
        .get_attribute("id")
        .unwrap_or_else(|| "console-component".to_string());
    let output_id = format!("{}-output", component_id);

    let Some(output) = get_element_by_id(output_id.as_str()) else {
        error!("No output box for log view component.");
        return;
    };

    let text = output.text_content().unwrap_or_default();

    if text.trim().is_empty() {
        try_inner_text("#status", "No log output to export.");
        return;
    }

    let Some(window) = web_sys::window() else {
        error!("Failed to export plain text log: window unavailable.");
        try_inner_text("#status", "Failed to export plain text log.");
        return;
    };

    let Some(document) = window.document() else {
        error!("Failed to export plain text log: document unavailable.");
        try_inner_text("#status", "Failed to export plain text log.");
        return;
    };

    let Some(body) = document.body() else {
        gloo::console::error!("Failed to export plain text log: document.body unavailable.");
        try_inner_text("#status", "Failed to export plain text log.");
        return;
    };

    let parts = js_sys::Array::new();
    parts.push(&JsValue::from_str(text.as_str()));

    let blob_opts = web_sys::BlobPropertyBag::new();
    blob_opts.set_type("text/plain;charset=utf-8");

    let Ok(blob) = web_sys::Blob::new_with_str_sequence_and_options(&parts, &blob_opts) else {
        error!("Failed to export plain text log: blob creation failed.");
        try_inner_text("#status", "Failed to export plain text log.");
        return;
    };

    let Ok(url) = web_sys::Url::create_object_url_with_blob(&blob) else {
        error!("Failed to export plain text log: object URL creation failed.");
        try_inner_text("#status", "Failed to export plain text log.");
        return;
    };

    let result = (|| -> std::result::Result<(), JsValue> {
        let anchor = document.create_element("a")?;
        anchor.set_attribute("href", url.as_str())?;
        anchor.set_attribute("download", "build.txt")?;
        body.append_child(&anchor)?;

        let anchor_html = anchor.dyn_into::<web_sys::HtmlElement>()?;
        anchor_html.click();
        let _ = body.remove_child(&anchor_html);

        Ok(())
    })();

    let _ = web_sys::Url::revoke_object_url(url.as_str());

    if result.is_err() {
        gloo::console::error!("Failed to export plain text log.");
        try_inner_text("#status", "Failed to export plain text log.");
        return;
    }

    try_inner_text("#status", "Plain text log downloaded.");
}

#[callback("startTask")]
async fn start_task_from_nav(project: String, action: String) {
    start_and_connect_console_view(action.as_str(), project.as_str()).await;
}

#[callback("startTaskWithCommand")]
async fn start_task_with_command_from_nav(project: String, action: String, command: String) {
    start_and_connect_console_view_with_command(
        action.as_str(),
        project.as_str(),
        command.as_str(),
    )
    .await;
}

#[callback("connectToTask")]
async fn connect_to_task(id: String, project: String) {
    log!("Connecting to task in", &project);

    let Some(component) = get_element_by_id(id.as_str()) else {
        error!("No console component found.", id.as_str());
        return;
    };

    let connection_id = js_sys::Date::now().to_string();

    let _ = component.set_attribute("task_exited", "false");
    let _ = component.set_attribute("connection_id", connection_id.as_str());

    spawn_local(async move {
        let task_key = fetch_running_task_key(project.as_str())
            .await
            .unwrap_or_else(|| format!("all-{}", project));

        if let Some(component) = get_element_by_id(id.as_str()) {
            let _ = component.set_attribute("task_key", task_key.as_str());
        }

        connect_console_view(id, task_key, project, connection_id, true).await;
    });
}

async fn attach_running_log(id: String, project: String, file: String, log_action: String) {
    let Some(task_key) = fetch_running_task_key(project.as_str()).await else {
        load_latest_raw_log(id, project, file, log_action);
        return;
    };

    let Some(component) = get_element_by_id(id.as_str()) else {
        error!("No console component found.", id.as_str());
        return;
    };

    let connection_id = js_sys::Date::now().to_string();

    let _ = component.set_attribute("task_exited", "false");
    let _ = component.set_attribute("connection_id", connection_id.as_str());
    let _ = component.set_attribute("task_key", task_key.as_str());

    connect_console_view(id, task_key, project, connection_id, true).await;
}

#[derive(Deserialize)]
struct LatestLogMetadata {
    #[serde(default)]
    latest_built_commit: String,
}

#[derive(Deserialize)]
struct LatestLogResponse {
    ok: bool,
    found: bool,
    metadata: Option<LatestLogMetadata>,
}

#[derive(Deserialize)]
struct RunningTaskResponse {
    task_key: Option<String>,
}

async fn fetch_running_task_key(project: &str) -> Option<String> {
    let endpoint = format!("/running/task?project={}", url_encode(project));

    let response = gloo_net::http::Request::get(endpoint.as_str())
        .send()
        .await
        .ok()?;
    let body = response.text().await.ok()?;

    serde_json::from_str::<RunningTaskResponse>(body.as_str())
        .ok()?
        .task_key
}

async fn fetch_latest_log_response(action: &str, project: &str) -> Option<LatestLogResponse> {
    let endpoint = format!(
        "/log/latest?project={}&action={}",
        url_encode(project),
        url_encode(action)
    );

    let response = gloo_net::http::Request::get(endpoint.as_str())
        .send()
        .await
        .ok()?;
    let body = response.text().await.ok()?;
    let payload = serde_json::from_str::<LatestLogResponse>(body.as_str()).ok()?;

    if !payload.ok || !payload.found {
        return None;
    }

    Some(payload)
}

async fn refresh_latest_built_commit(component_id: String) {
    let Some(component) = get_element_by_id(component_id.as_str()) else {
        return;
    };

    let action = component.get_attribute("action").unwrap_or_default();
    let project = component
        .get_attribute("project")
        .unwrap_or_default()
        .replace('\\', "/");

    if action.trim().is_empty()
        || project.trim().is_empty()
        || action == "terminal"
        || action == "history-log"
    {
        return;
    }

    let Some(payload) = fetch_latest_log_response(action.as_str(), project.as_str()).await else {
        return;
    };

    let Some(metadata) = payload.metadata else {
        return;
    };

    let _ = component.set_attribute("latest_built_commit", metadata.latest_built_commit.as_str());
}

async fn start_and_connect_console_view(action: &str, project: &str) {
    start_and_connect_console_view_with_command(action, project, "").await;
}

async fn start_and_connect_console_view_with_command(action: &str, project: &str, command: &str) {
    log!("action", action);

    let command = (!command.is_empty()).then_some(command);

    let Some(task_key) = start_task(project, action, command).await else {
        error!("No task started.");
        return;
    };

    log!("Started ", &task_key);

    let Some(component) = get_element("console-component") else {
        error!("No console component found.");
        return;
    };

    let id = component
        .get_attribute("id")
        .unwrap_or_else(|| "console-component".to_string());

    let _ = component.set_attribute("connect", "");

    if component
        .set_attribute("task_key", task_key.as_str())
        .is_err()
    {
        error!("Failed to set task_key attribute on console component.");
    }

    if component.set_attribute("task_exited", "false").is_err() {
        error!("Failed to set task_exited attribute on console component.");
    }

    if component
        .set_attribute("connect", task_key.as_str())
        .is_err()
    {
        error!("Failed to set connect attribute on console component.");
    }

    log!("Started hand over focus");
    focus_console_output(&id);
}

fn is_active_console_connection(component_id: &str, task_key: &str, connection_id: &str) -> bool {
    let Some(component) = get_element_by_id(component_id) else {
        return false;
    };

    let active_task_key = component.get_attribute("task_key").unwrap_or_default();
    let active_connection_id = component.get_attribute("connection_id").unwrap_or_default();

    active_task_key == task_key && active_connection_id == connection_id
}

async fn connect_console_view(
    id: String,
    task_key: String,
    project: String,
    connection_id: String,
    log_all: bool,
) {
    let ws = WebSocket::open("ws://127.0.0.1:2003/runner");

    if ws.is_err() {
        error!("Failed to open websocket");

        if is_active_console_connection(id.as_str(), task_key.as_str(), connection_id.as_str()) {
            try_inner_text("#status", "Disconnected");
        }

        return;
    }

    log!(
        "WebSocket connected to runner, attaching to task",
        &task_key
    );

    let (mut ws_write, mut ws_read) = ws.unwrap().split();
    let (input_tx, mut input_rx) = mpsc::unbounded::<String>();

    spawn_local(async move {
        while let Some(message) = input_rx.next().await {
            log!("WebSocket send", &message);

            if let Err(err) = ws_write.send(Message::Text(message)).await {
                error!("Failed to send websocket message", format!("{err:?}"));
                break;
            }
        }
    });

    setup_stdin_handler(&id, task_key.clone(), input_tx.clone());

    let attach_action = Action {
        action: "attach".to_string(),
        log_all: log_all,
        folder: None,
        command: None,
        stdin: None,
        task_key: Some(task_key.clone()),
        project: Some(project.clone()),
    };

    let json_string = match serde_json::to_string(&attach_action) {
        Ok(json) => json,
        Err(err) => {
            error!("Failed to serialize attach action", format!("{err:?}"));
            return;
        }
    };

    if let Err(err) = input_tx.unbounded_send(json_string) {
        error!("Failed to enqueue attach action", format!("{err:?}"));
        return;
    }

    while let Some(message) = ws_read.next().await {
        if !is_active_console_connection(id.as_str(), task_key.as_str(), connection_id.as_str()) {
            log!(
                "Dropping websocket lines, connection is no longer active",
                &task_key
            );
            break;
        }

        match message {
            Ok(Message::Text(text)) => {
                log!("WebSocket incoming line", &text);
                process_build_output(id.as_str(), text);
            }
            Ok(Message::Bytes(_)) => {
                gloo::console::error!("Expecting string got binary data.");
            }
            Err(err) => {
                gloo::console::error!("WebSocket receive error", format!("{err:?}"));
                break;
            }
        }
    }

    let task_exited = get_element_by_id(id.as_str())
        .and_then(|component| component.get_attribute("task_exited"))
        .is_some_and(|value| value == "true");

    if !task_exited
        && is_active_console_connection(id.as_str(), task_key.as_str(), connection_id.as_str())
    {
        try_inner_text("#status", "Disconnected");
    }
}

fn single_char_key(key: &str) -> Option<char> {
    let mut chars = key.chars();
    let ch = chars.next()?;

    if chars.next().is_some() {
        None
    } else {
        Some(ch)
    }
}

fn key_to_terminal_input(event: &web_sys::KeyboardEvent) -> Option<String> {
    let key = event.key();

    if event.ctrl_key() && event.shift_key() {
        if let Some(ch) = single_char_key(&key) {
            let ch = ch.to_ascii_lowercase();
            if ch == 'c' || ch == 'v' {
                return None;
            }
        }
    }

    if event.ctrl_key() {
        if let Some(ch) = single_char_key(&key) {
            let ch = ch.to_ascii_lowercase();
            if ch.is_ascii_lowercase() {
                let code = (ch as u8) - b'a' + 1;
                return Some((code as char).to_string());
            }
        }

        return match key.as_str() {
            "[" => Some("\u{1b}".to_string()),
            _ => None,
        };
    }

    match key.as_str() {
        "Enter" => Some("\r".to_string()),
        "Backspace" => Some("\u{7f}".to_string()),
        "Tab" => Some("\t".to_string()),
        "Escape" => Some("\u{1b}".to_string()),
        "ArrowUp" => Some("\u{1b}[A".to_string()),
        "ArrowDown" => Some("\u{1b}[B".to_string()),
        "ArrowRight" => Some("\u{1b}[C".to_string()),
        "ArrowLeft" => Some("\u{1b}[D".to_string()),
        "Home" => Some("\u{1b}[H".to_string()),
        "End" => Some("\u{1b}[F".to_string()),
        "PageUp" => Some("\u{1b}[5~".to_string()),
        "PageDown" => Some("\u{1b}[6~".to_string()),
        "Delete" => Some("\u{1b}[3~".to_string()),
        key if single_char_key(key).is_some() => Some(key.to_string()),
        _ => None,
    }
}

fn normalize_pasted_terminal_input(input: &str) -> String {
    let mut out = String::with_capacity(input.len());
    let mut chars = input.chars().peekable();

    while let Some(ch) = chars.next() {
        match ch {
            '\r' => {
                if matches!(chars.peek(), Some('\n')) {
                    let _ = chars.next();
                }
                out.push('\r');
            }
            '\n' => out.push('\r'),
            _ => out.push(ch),
        }
    }

    out
}

fn send_stdin_with_action(
    action_name: &str,
    stdin: String,
    task_key: &str,
    input_tx: &mpsc::UnboundedSender<String>,
) {
    let action = Action {
        action: action_name.to_string(),
        command: None,
        log_all: false,
        folder: None,
        stdin: Some(stdin),
        task_key: Some(task_key.to_string()),
        project: None,
    };

    let json = serde_json::to_string(&action);

    if json.is_err() {
        gloo::console::error!("Failed to create json action.");
        return;
    }

    if input_tx.unbounded_send(json.unwrap()).is_err() {
        gloo::console::error!("WebSocket for stdin channel is closed");
    }
}

fn send_stdin(stdin: String, task_key: &str, input_tx: &mpsc::UnboundedSender<String>) {
    send_stdin_with_action("STDIN", stdin, task_key, input_tx);
}

fn handle_copy_shortcut(event: &web_sys::KeyboardEvent) -> bool {
    if !(event.ctrl_key() && event.shift_key()) {
        return false;
    }

    if !event.key().eq_ignore_ascii_case("c") {
        return false;
    }

    event.prevent_default();
    event.stop_propagation();
    let _ = js_sys::eval("document.execCommand('copy')");
    true
}

fn handle_terminal_copy_paste_shortcuts(
    event: &web_sys::KeyboardEvent,
    task_key: &str,
    input_tx: &mpsc::UnboundedSender<String>,
) -> bool {
    if handle_copy_shortcut(event) {
        return true;
    }

    if !(event.ctrl_key() && event.shift_key()) {
        return false;
    }

    let key = event.key();
    let is_paste = key.eq_ignore_ascii_case("v");

    if is_paste {
        event.prevent_default();

        let output_tx = input_tx.clone();
        let task_key = task_key.to_string();
        spawn_local(async move {
            let Ok(value) = js_sys::eval(
                "navigator.clipboard && navigator.clipboard.readText ? navigator.clipboard.readText() : null",
            ) else {
                return;
            };

            if value.is_null() || value.is_undefined() {
                return;
            }

            let Ok(promise) = value.dyn_into::<js_sys::Promise>() else {
                return;
            };

            let Ok(clipboard_text) = JsFuture::from(promise).await else {
                return;
            };

            let Some(stdin) = clipboard_text.as_string() else {
                return;
            };

            let stdin = normalize_pasted_terminal_input(stdin.as_str());

            if stdin.is_empty() {
                return;
            }

            send_stdin(stdin, task_key.as_str(), &output_tx);
        });

        return true;
    }

    false
}

fn setup_log_output_shortcuts(id: &str) {
    let output_id = format!("{}-output", id);

    let output = match get_element_by_id(&output_id) {
        Some(output) => output,
        None => {
            gloo::console::error!("No output box for log view component.");
            return;
        }
    };

    let output_keydown = Closure::<dyn FnMut(_)>::new(move |event: web_sys::KeyboardEvent| {
        let _ = handle_copy_shortcut(&event);
    });

    if output
        .add_event_listener_with_callback("keydown", output_keydown.as_ref().unchecked_ref())
        .is_err()
    {
        gloo::console::error!("Failed to register log output keydown handler");
        return;
    }

    let focus_output = output.clone();
    let click_focus = Closure::<dyn FnMut(_)>::new(move |_event: web_sys::Event| {
        let _ = focus_output.focus();
    });

    if output
        .add_event_listener_with_callback("click", click_focus.as_ref().unchecked_ref())
        .is_err()
    {
        gloo::console::error!("Failed to register log output click handler");
        return;
    }

    let _ = output.focus();
    output_keydown.forget();
    click_focus.forget();
}

fn setup_stdin_handler(id: &str, task_key: String, input_tx: mpsc::UnboundedSender<String>) {
    let output_id = format!("{}-output", id);

    let output = match get_element_by_id(&output_id) {
        Some(output) => output,
        None => {
            gloo::console::error!("No output box for build component.");
            return;
        }
    };

    let output_tx = input_tx.clone();
    let output_keydown = Closure::<dyn FnMut(_)>::new(move |event: web_sys::KeyboardEvent| {
        if handle_terminal_copy_paste_shortcuts(&event, task_key.as_str(), &output_tx) {
            return;
        }

        let Some(stdin) = key_to_terminal_input(&event) else {
            return;
        };

        event.prevent_default();

        if stdin == "\t" {
            send_stdin_with_action("POWER_AUTO_COMPLETE", stdin, task_key.as_str(), &output_tx);
        } else {
            send_stdin(stdin, task_key.as_str(), &output_tx);
        }
    });

    if output
        .add_event_listener_with_callback("keydown", output_keydown.as_ref().unchecked_ref())
        .is_err()
    {
        error!("Failed to register output keydown handler");
        return;
    }

    let focus_output = output.clone();
    let click_focus = Closure::<dyn FnMut(_)>::new(move |_event: web_sys::Event| {
        let _ = focus_output.focus();
    });

    if output
        .add_event_listener_with_callback("click", click_focus.as_ref().unchecked_ref())
        .is_err()
    {
        error!("Failed to register output click handler");
        return;
    }

    output_keydown.forget();
    click_focus.forget();
}

fn normalize_power_cursor_col(action: &str, cursor_col: Option<usize>) -> Option<usize> {
    if action == "POWER_AUTO_COMPLETE" {
        return Some(cursor_col.unwrap_or(0).max(1));
    }

    cursor_col
}

fn process_build_output(component_id: &str, chunk: String) {
    let output_id = format!("{}-output", component_id);

    let element = match get_element_by_id(output_id.as_str()) {
        Some(element) => element,
        None => {
            error!("No output box for build.");
            return;
        }
    };

    let resp: std::result::Result<ActionResponse, _> = serde_json::from_str(&chunk);

    if resp.is_err() {
        error!("Invalid response", chunk);
        return;
    }

    let resp = resp.unwrap();
    log!("action in ws", &resp.action);

    if resp.status.is_some() {
        handle_status(component_id, resp);
        return;
    }

    if let Some(stdout) = resp.stdout {
        log!("action", &resp.action, "chunk", chunk);

        // an extra space is needed on powershell, add it
        let mut stdout = stdout;
        let visible_stdout = ANSI_CSI_RE.replace_all(&stdout, "");

        // powershell issue
        if !visible_stdout.ends_with(char::is_whitespace)
            && visible_stdout
                .chars()
                .last()
                .is_some_and(|c| !c.is_control())
        {
            stdout.push(' ');
        }

        if resp.action == "SCREEN" || resp.action == "POWERLINE" {
            let rendered = match (resp.cursor_row, resp.cursor_col) {
                (Some(row), Some(col)) => {
                    color::render_terminal_screen_with_cursor(&stdout, row, col)
                }
                _ => color::render_terminal_screen(&stdout),
            };

            if resp.action == "SCREEN" {
                element.set_class_name("terminal-output terminal-fullscreen");
            } else {
                element.set_class_name("terminal-output");
            }

            element.set_inner_html(&rendered);
            element.set_scroll_top(element.scroll_height());
            return;
        }

        if resp.action == "POWER_SINGLE_LINE" || resp.action == "POWER_AUTO_COMPLETE" {
            element.set_class_name("terminal-output");

            let Some(component) = ConsoleComponent::get_component(component_id) else {
                gloo::console::error!("No console component found for output.", component_id);
                return;
            };

            let cursor_col = normalize_power_cursor_col(resp.action.as_str(), resp.cursor_col);
            let clear_to_eol_after_chunk = resp.action == "POWER_AUTO_COMPLETE";

            let rendered = {
                let mut context = component.borrow_mut();
                color::append_ansi_chunk_with_options(
                    &mut context.ansi_render_state,
                    &stdout,
                    cursor_col,
                    clear_to_eol_after_chunk,
                )
            };

            element.set_inner_html(&rendered);
            element.set_scroll_top(element.scroll_height());
            return;
        }

        element.set_class_name("terminal-output");

        let Some(component) = ConsoleComponent::get_component(component_id) else {
            error!("No console component found for output.", component_id);
            return;
        };

        let rendered = {
            let mut context = component.borrow_mut();
            color::append_ansi_chunk(&mut context.ansi_render_state, &stdout, resp.cursor_col)
        };

        element.set_inner_html(&rendered);
        element.set_scroll_top(element.scroll_height());
    }
}

fn handle_status(component_id: &str, line: ActionResponse) {
    if line.status.is_none() {
        error!("No status");
        return;
    }

    let status = line.status.unwrap();

    let Some(component) = get_element_by_id(component_id) else {
        error!(
            "No console component found for status update.",
            component_id
        );
        return;
    };

    let action = status_action_label(&component);

    match status.as_str() {
        "status: RUNNING" => {
            try_inner_text("#status", format!("Running {action}").as_str());
            let _ = component.set_attribute("task_exited", "false");
        }
        "status: FAILED" => {
            try_inner_text("#status", format!("Done {action}").as_str());
            let _ = component.set_attribute("task_exited", "true");

            let refresh_component_id = component_id.to_string();
            spawn_local(async move {
                refresh_latest_built_commit(refresh_component_id).await;
            });
        }
        "status: ABORTED" => {
            try_inner_text("#status", format!("Aborted {action}").as_str());
            let _ = component.set_attribute("task_exited", "true");
        }
        "status: SUCCESS" => {
            try_inner_text("#status", format!("Done {action}").as_str());
            let _ = component.set_attribute("task_exited", "true");

            let refresh_component_id = component_id.to_string();
            spawn_local(async move {
                refresh_latest_built_commit(refresh_component_id).await;
            });

            if action == "clone" {
                let clone_target = component.get_attribute("clone_target").unwrap_or_default();
                if !clone_target.is_empty() {
                    if let Some(window) = web_sys::window() {
                        let settings_url = format!(
                            "/settings?project={}",
                            js_sys::encode_uri_component(clone_target.as_str())
                        );
                        let _ = window.location().set_href(settings_url.as_str());
                    }
                }
            }
        }
        _ => {
            gloo::console::error!("Unknown status from runner:", status.as_str());
        }
    }
}

fn status_action_label(component: &web_sys::Element) -> String {
    let action = component.get_attribute("action").unwrap_or_default();

    if action != "Log" {
        return action;
    }

    component
        .get_attribute("task_key")
        .and_then(|task_key| {
            task_key
                .split_once('-')
                .map(|(action, _)| action.to_string())
        })
        .unwrap_or(action)
}

#[cfg(test)]
mod tests {
    use super::{normalize_pasted_terminal_input, normalize_power_cursor_col, single_char_key};

    #[test]
    fn single_char_key_accepts_ascii_character() {
        assert_eq!(single_char_key("a"), Some('a'));
    }

    #[test]
    fn single_char_key_accepts_unicode_character() {
        assert_eq!(single_char_key("å"), Some('å'));
        assert_eq!(single_char_key("ä"), Some('ä'));
        assert_eq!(single_char_key("ö"), Some('ö'));
    }

    #[test]
    fn single_char_key_rejects_longer_keys() {
        assert_eq!(single_char_key("Enter"), None);
        assert_eq!(single_char_key("ab"), None);
    }

    #[test]
    fn normalize_pasted_terminal_input_converts_lf_to_cr() {
        assert_eq!(normalize_pasted_terminal_input("a\nb\n"), "a\rb\r");
    }

    #[test]
    fn normalize_pasted_terminal_input_converts_crlf_to_single_cr() {
        assert_eq!(normalize_pasted_terminal_input("a\r\nb\r\n"), "a\rb\r");
    }

    #[test]
    fn normalize_pasted_terminal_input_preserves_non_newline_text() {
        assert_eq!(
            normalize_pasted_terminal_input("hello\tworld"),
            "hello\tworld"
        );
    }

    #[test]
    fn power_autocomplete_cursor_col_is_never_zero() {
        assert_eq!(
            normalize_power_cursor_col("POWER_AUTO_COMPLETE", Some(0)),
            Some(1)
        );
        assert_eq!(
            normalize_power_cursor_col("POWER_AUTO_COMPLETE", None),
            Some(1)
        );
        assert_eq!(
            normalize_power_cursor_col("POWER_AUTO_COMPLETE", Some(8)),
            Some(8)
        );
    }

    #[test]
    fn non_autocomplete_cursor_col_is_unchanged() {
        assert_eq!(
            normalize_power_cursor_col("POWER_SINGLE_LINE", Some(0)),
            Some(0)
        );
        assert_eq!(normalize_power_cursor_col("STDOUT", None), None);
    }
}
