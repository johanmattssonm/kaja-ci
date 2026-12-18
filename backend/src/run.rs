use actix_web::{HttpResponse, Responder, web};
use serde::Serialize;

use crate::app::APP_DATA;
use crate::runner::{RunGetParams, RunTaskError, delete_previous_history, start_run_task};

#[derive(Serialize)]
struct RunTaskResponse {
    ok: bool,
    already_running_task: bool,
    #[serde(skip_serializing_if = "Option::is_none")]
    task: Option<String>,
    #[serde(skip_serializing_if = "Option::is_none")]
    message: Option<String>,
}

async fn run_with_params(params: RunGetParams) -> impl Responder {
    if let Some(cmd) = &params.command
        && cmd != "terminal"
    {
        let app = APP_DATA.read().await;

        if !app.running_project.is_empty() {
            return HttpResponse::Conflict().json(RunTaskResponse {
                ok: false,
                already_running_task: true,
                task: Some(String::new()),
                message: Some(
                    "A task is already running. Can't create a new task until it finishes."
                        .to_string(),
                ),
            });
        }
    }

    let task = start_run_task(
        params.project.clone(),
        params.task_key.clone(),
        params.command.clone(),
    )
    .await;

    if let Err(err) = &task {
        eprintln!("Failed to start task: {err}");
    }

    delete_previous_history(&params.project).await;

    match task {
        Ok(task_key) => HttpResponse::Ok().json(RunTaskResponse {
            ok: true,
            already_running_task: false,
            task: Some(task_key),
            message: None,
        }),
        Err(err) => {
            let message = err.to_string();
            eprintln!("failed running because {message}");

            let mut status = match err {
                RunTaskError::ConflictingTask(_) => HttpResponse::Conflict(),
                RunTaskError::Internal(_) => HttpResponse::InternalServerError(),
                RunTaskError::InvalidProjectFolder | RunTaskError::NoCommandConfigured(_) => {
                    HttpResponse::BadRequest()
                }
            };

            status.json(RunTaskResponse {
                ok: false,
                already_running_task: false,
                task: None,
                message: Some(message),
            })
        }
    }
}

#[actix_web::get("/run")]
pub async fn run_get(params: web::Query<RunGetParams>) -> impl Responder {
    run_with_params(params.into_inner()).await
}

#[actix_web::post("/run")]
pub async fn run_post(params: web::Query<RunGetParams>) -> impl Responder {
    run_with_params(params.into_inner()).await
}
