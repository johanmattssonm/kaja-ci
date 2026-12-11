use actix_web::{HttpResponse, Responder, web};
use serde::Deserialize;

use crate::app::{APP_DATA, AppData};
use crate::powershellrunner::{self, AbortTaskReason};

#[derive(Deserialize)]
pub struct AbortParams {
    pub project: Option<String>,
    pub task_key: Option<String>,
}

fn resolve_task_key(app: &AppData, params: &AbortParams) -> Option<String> {
    if let Some(task_key) = params.task_key.as_deref().filter(|value| !value.is_empty()) {
        return Some(task_key.to_string());
    }

    let project = params.project.as_deref()?.trim();

    if project.is_empty() {
        return None;
    }

    if app.tasks.contains_key(project) {
        return Some(project.to_string());
    }

    if app.running_project == project && !app.running_task_name.is_empty() {
        return Some(format!("{}-{}", app.running_task_name, app.running_project));
    }

    None
}

#[derive(serde::Serialize)]
#[serde(rename_all = "snake_case")]
enum AbortReason {
    Aborted,
    TaskNotFound,
    NotRunning,
    AlreadyExited,
    NoTaskKey,
    InternalError,
}

async fn abort_with_params(params: AbortParams) -> HttpResponse {
    let task_key = {
        let app = APP_DATA.read().await;

        let Some(task_key) = resolve_task_key(&app, &params) else {
            return HttpResponse::Ok().json(serde_json::json!({
                "ok": true,
                "reason": AbortReason::NoTaskKey,
                "message": "No task key provided; nothing to abort."
            }));
        };

        task_key
    };

    let abort_reason = match powershellrunner::abort_task(task_key.as_str()) {
        Ok(reason) => reason,
        Err(err) => {
            return HttpResponse::InternalServerError().json(serde_json::json!({
                "ok": false,
                "reason": AbortReason::InternalError,
                "message": err.to_string(),
                "task_key": task_key,
            }));
        }
    };

    let mut app = APP_DATA.write().await;
    let _ = app.drop_task_by_key(task_key.as_str());

    let (reason, message) = match abort_reason {
        AbortTaskReason::Aborted => (
            AbortReason::Aborted,
            format!("Abort requested for task {task_key}."),
        ),
        AbortTaskReason::TaskNotFound => (
            AbortReason::TaskNotFound,
            format!("Task {task_key} was not found."),
        ),
        AbortTaskReason::NotRunning => (
            AbortReason::NotRunning,
            format!("Task {task_key} is not running."),
        ),
        AbortTaskReason::AlreadyExited => (
            AbortReason::AlreadyExited,
            format!("Task {task_key} already exited."),
        ),
        AbortTaskReason::Internal => (
            AbortReason::InternalError,
            format!("Abort failed for task {task_key}."),
        ),
    };

    HttpResponse::Ok().json(serde_json::json!({
        "ok": true,
        "reason": reason,
        "message": message,
        "task_key": task_key,
    }))
}

#[actix_web::post("/abort")]
pub async fn abort(params: web::Query<AbortParams>) -> impl Responder {
    abort_with_params(params.into_inner()).await
}
