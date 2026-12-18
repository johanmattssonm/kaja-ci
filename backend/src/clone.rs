use std::path::{Path, PathBuf};

use crate::powershellrunner::default_path_to_shell;
use crate::settingsfile::{
    AppSettings, kaja_ci_base_dir, kaja_ci_projects_dir, kaja_ci_settings_path,
};
use actix_web::http::header::ContentType;
use actix_web::{HttpResponse, Responder, web};
use kaja_html_macro::html;

use serde::Deserialize;

#[derive(Debug, Deserialize)]
pub struct CloneParams {
    pub repo: Option<String>,
    #[serde(rename = "clone-command")]
    pub clone_command: Option<String>,
    pub project: Option<String>,
}

#[actix_web::get("/clone")]
pub async fn clone_handler(params: web::Query<CloneParams>) -> impl Responder {
    clone_page(&params, false)
}

#[actix_web::get("/compact-clone")]
pub async fn compact_clone_handler(params: web::Query<CloneParams>) -> impl Responder {
    clone_page(&params, true)
}

pub fn load_settings() -> Result<AppSettings, String> {
    let base_dir = kaja_ci_base_dir()?;
    std::fs::create_dir_all(base_dir.as_path())
        .map_err(|err| format!("Failed to create {}: {err}", base_dir.display()))?;

    let settings_path = kaja_ci_settings_path()?;

    if !settings_path.exists() {
        let content = serde_json::to_string_pretty(&AppSettings::default())
            .map_err(|err| format!("Failed to serialize default settings: {err}"))?;

        std::fs::write(settings_path.as_path(), content)
            .map_err(|err| format!("Failed to write {}: {err}", settings_path.display()))?;
        return Ok(AppSettings::default());
    }

    let content = std::fs::read_to_string(settings_path.as_path())
        .map_err(|err| format!("Failed to read {}: {err}", settings_path.display()))?;

    serde_json::from_str::<AppSettings>(content.as_str())
        .map_err(|err| format!("Failed to parse {}: {err}", settings_path.display()))
}

pub fn save_settings(settings: &AppSettings) -> Result<(), String> {
    let settings_path = kaja_ci_settings_path()?;
    let content = serde_json::to_string_pretty(settings)
        .map_err(|err| format!("Failed to serialize settings: {err}"))?;

    std::fs::write(settings_path.as_path(), content)
        .map_err(|err| format!("Failed to write {}: {err}", settings_path.display()))
}

pub fn ensure_project_in_settings(project_path: &Path) -> Result<(), String> {
    let mut settings = load_settings()?;
    let project = normalize_project_path(project_path);

    if !settings
        .projects
        .iter()
        .any(|existing| existing == &project)
    {
        settings.projects.push(project);
        save_settings(&settings)?;
    }

    Ok(())
}

pub fn add_existing_project(project_path: &str) -> Result<PathBuf, String> {
    let input = project_path.trim();
    if input.is_empty() {
        return Err("Project path is required.".to_string());
    }

    let canonical = std::fs::canonicalize(input)
        .map_err(|err| format!("Failed to resolve project path '{input}': {err}"))?;

    if !canonical.is_dir() {
        return Err("Project folder does not exist.".to_string());
    }

    let metadata = std::fs::metadata(canonical.as_path())
        .map_err(|err| format!("Failed to read project folder metadata: {err}"))?;

    if metadata.permissions().readonly() {
        return Err("Project folder is not writable.".to_string());
    }

    ensure_project_in_settings(canonical.as_path())?;
    ensure_project_ci_defaults(canonical.as_path())?;

    Ok(canonical)
}

pub fn normalize_project_path(path: &Path) -> String {
    path.to_string_lossy().replace('\\', "/")
}

pub fn default_terminal_command() -> String {
    #[cfg(target_os = "windows")]
    {
        return "powershell.exe".to_string();
    }

    #[cfg(target_os = "macos")]
    {
        return "zsh".to_string();
    }

    #[cfg(target_os = "linux")]
    {
        return "bash".to_string();
    }

    #[cfg(not(any(target_os = "windows", target_os = "macos", target_os = "linux")))]
    {
        "bash".to_string()
    }
}

pub fn default_ci_json_value() -> serde_json::Value {
    serde_json::json!({
        "tasks": [
            {
                "command": "git fetch --all",
                "task": "git",
                "run-default": true
            },
            {
                "command": "",
                "task": "build",
                "run-default": true
            },
            {
                "command": "",
                "task": "test",
                "run-default": true
            },
            {
                "command": "",
                "task": "release",
                "run-default": false
            },
            {
                "command": "",
                "task": "clean",
                "run-default": false
            },
            {
                "command": default_terminal_command(),
                "task": "terminal",
                "run-default": false
            }
        ],
        "scheduled-run": [
            {
                "frequency": "daily",
                "at": "21:00"
            }
        ],
        "path-to-shell": default_path_to_shell()
    })
}

pub fn ensure_project_ci_defaults(project_path: &Path) -> Result<(), String> {
    let ci_path = project_path.join("ci.json");

    if !ci_path.exists() {
        let defaults = default_ci_json_value();
        let content = serde_json::to_string_pretty(&defaults)
            .map_err(|err| format!("Failed to serialize default ci.json: {err}"))?;

        return std::fs::write(ci_path.as_path(), content)
            .map_err(|err| format!("Failed to write {}: {err}", ci_path.display()));
    }

    let content = std::fs::read_to_string(ci_path.as_path())
        .map_err(|err| format!("Failed to read {}: {err}", ci_path.display()))?;

    let Ok(mut value) = serde_json::from_str::<serde_json::Value>(content.as_str()) else {
        return Ok(());
    };

    let Some(object) = value.as_object_mut() else {
        return Ok(());
    };

    let is_unset = object
        .get("path-to-shell")
        .and_then(|value| value.as_str())
        .is_none_or(|value| value.trim().is_empty());

    if !is_unset {
        return Ok(());
    }

    object.insert(
        "path-to-shell".to_string(),
        serde_json::Value::String(default_path_to_shell()),
    );

    let content = serde_json::to_string_pretty(&value)
        .map_err(|err| format!("Failed to serialize ci.json: {err}"))?;

    std::fs::write(ci_path.as_path(), content)
        .map_err(|err| format!("Failed to write {}: {err}", ci_path.display()))
}

pub fn clone_target_dir_from_command(
    clone_command: &str,
    project_folder: &Path,
) -> Result<PathBuf, String> {
    let parts = shell_words::split(clone_command)
        .map_err(|err| format!("Failed to parse clone command: {err}"))?;

    if parts.len() < 3 || parts[0] != "git" || parts[1] != "clone" {
        return Err(
            "Invalid clone command. Expected: git clone <repo-url> [target-dir]".to_string(),
        );
    }

    let positional_args: Vec<&str> = parts
        .iter()
        .skip(2)
        .filter(|arg| !arg.starts_with('-'))
        .map(|arg| arg.as_str())
        .collect();

    let repo_url = positional_args
        .first()
        .ok_or_else(|| "Invalid clone command. Missing repository URL".to_string())?;

    let target_dir = if let Some(target) = positional_args.get(1) {
        let target_path = PathBuf::from(target);
        if target_path.is_absolute() {
            target_path
        } else {
            project_folder.join(target_path)
        }
    } else {
        project_folder.join(repo_name(repo_url)?.as_str())
    };

    Ok(target_dir)
}

fn repo_name(repo_url: &str) -> Result<String, String> {
    let clean = repo_url.trim().trim_end_matches('/');
    let last = clean
        .rsplit('/')
        .next()
        .ok_or_else(|| "Invalid repository URL".to_string())?;

    let name = last.strip_suffix(".git").unwrap_or(last).trim();

    if name.is_empty() {
        return Err("Could not infer repository name from URL".to_string());
    }

    Ok(name.to_string())
}

pub fn clone_command_from_input(value: &str) -> Result<String, String> {
    let value = value.trim();

    if value.is_empty() {
        return Err("Repository URL is empty".to_string());
    }

    if value.starts_with("git clone") {
        return Ok(value.to_string());
    }

    Ok(format!("git clone {value}"))
}

pub(crate) fn clone_page(params: &CloneParams, compact: bool) -> HttpResponse {
    let mut project = params.project.clone().unwrap_or_default();
    let mut success_message = String::new();
    let mut error_message = String::new();
    let mut clone_command = String::new();
    let mut clone_target = String::new();

    let repo_input = params.repo.as_ref().or(params.clone_command.as_ref());

    if matches!(
        params.clone_command.as_ref(),
        Some(value) if value.trim().is_empty()
    ) {
        error_message = "no git clone command provided".to_string();
    }

    if project.is_empty() {
        project = kaja_ci_projects_dir()
            .map(|path| path.to_string_lossy().to_string())
            .unwrap_or_default();
    }

    if error_message.is_empty() {
        if let Some(repo_input) = repo_input {
            match clone_command_from_input(repo_input) {
                Ok(command) => {
                    clone_command = command;

                    success_message = "Ready to run clone command".to_string();

                    if !project.is_empty() {
                        let project_folder = std::path::Path::new(project.as_str());
                        if let Ok(target_dir) =
                            clone_target_dir_from_command(clone_command.as_str(), project_folder)
                        {
                            clone_target = target_dir.to_string_lossy().to_string();
                        }
                    }
                }
                Err(err) => {
                    error_message = err;
                }
            }
        }
    }

    let title = if compact {
        "CI Clone"
    } else {
        "Clone repository"
    };

    let content = html! {{
        <!doctype html>
        <html lang="en">
            <head>
                <meta charset="UTF-8" />
                <meta name="viewport" content="width=device-width, initial-scale=1.0" />
                <title>$title</title>
                <script type="module" src="pkg/main.js" defer></script>
                <link rel="stylesheet" href="pkg/styles.css" />
            </head>

            <body>
                <nav class="top-bar" aria-label="Primary">
                    <a class="top-bar-link" href="/">Home</a>
                    <rust>
                        if !project.is_empty() {
                            <markup>
                                <a class="top-bar-link" href="#" data-project="$project" data-action="clone" data-command="$clone_command" onclick="startTaskWithCommand(this.dataset.project, this.dataset.action, this.dataset.command)">Rerun</a>
                                <a class="top-bar-link" href="#" data-project="$project" onclick="abort(this.dataset.project)">Abort</a>
                            </markup>
                        }
                    </rust>
                </nav>

                <main>
                    <h1>$title</h1>

                    <rust>
                        if !success_message.is_empty() {
                            <markup>
                                <p>$success_message</p>
                            </markup>
                        }
                    </rust>

                    <rust>
                        if !error_message.is_empty() {
                            <markup>
                                <p>$error_message</p>
                            </markup>
                        }
                    </rust>

                    <console-component
                        project="$project"
                        action="clone"
                        custom_label="clone"
                        command="$clone_command"
                        clone_target="$clone_target">
                    </console-component>
                </main>
            </body>
        </html>
    }};

    HttpResponse::Ok()
        .content_type(ContentType::html())
        .body(content)
}
