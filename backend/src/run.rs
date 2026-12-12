use actix_web::http::header::ContentType;
use actix_web::{HttpResponse, Responder, web};

use crate::app::APP_DATA;
use crate::runner::{RunGetParams, RunTaskError, delete_previous_history, start_run_task};

async fn run_with_params(params: RunGetParams) -> impl Responder {
    println!("/run {0}", params.task_key);

    if let Some(cmd) = &params.command
        && cmd != "terminal"
    {
        let app = APP_DATA.read().await;

        if !app.running_project.is_empty() {
            return HttpResponse::Conflict()
                .content_type(ContentType::json())
                .body(
                    serde_json::json!({
                        "ok": false,
                        "message": "A task is already running. Can't create a new task until it finishes.",
                        "task": &"".to_string(),
                    })
                    .to_string(),
                );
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
    } else {
        println!("Started {}", task.as_ref().unwrap());
    }

    delete_previous_history(&params.project).await;

    match task {
        Ok(task_key) => {
            println!("running {task_key}");
            HttpResponse::Ok().json(serde_json::json!({
                "ok": true,
                "task": task_key
            }))
        }
        Err(err) => {
            let message = err.to_string();
            let running_task = match &err {
                RunTaskError::AlreadyRunning(task_key) => Some(task_key.clone()),
                _ => None,
            };

            eprintln!("failed running because {message}");

            let mut status = match err {
                RunTaskError::AlreadyRunning(_) | RunTaskError::ConflictingTask(_) => {
                    HttpResponse::Conflict()
                }
                RunTaskError::Internal(_) => HttpResponse::InternalServerError(),
                RunTaskError::InvalidProjectFolder | RunTaskError::NoCommandConfigured(_) => {
                    HttpResponse::BadRequest()
                }
            };

            status.content_type(ContentType::json()).body(
                serde_json::json!({
                    "ok": false,
                    "message": message,
                    "task": running_task,
                })
                .to_string(),
            )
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
