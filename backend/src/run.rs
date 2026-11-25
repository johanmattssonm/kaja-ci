use actix_web::http::header::ContentType;
use actix_web::{HttpResponse, Responder, web};

use crate::runner::{RunGetParams, RunTaskError, start_run_task};

#[actix_web::get("/run")]
pub async fn run(params: web::Query<RunGetParams>) -> impl Responder {
    println!("/run {0}", params.task_key);

    let task = start_run_task(
        params.project.clone(),
        params.task_key.clone(),
        params.command.clone(),
        None,
    )
    .await;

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

            println!("failed running because {message}");

            let mut status = match err {
                RunTaskError::AlreadyRunning(_) => HttpResponse::Conflict(),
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
