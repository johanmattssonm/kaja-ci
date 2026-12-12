use actix_web::http::header::ContentType;
use actix_web::{HttpResponse, Responder};
use serde::Serialize;
use std::fmt;
use std::fmt::Display;

use crate::app::APP_DATA;

#[derive(Serialize)]
struct Status {
    project: String,
    task: String,
    num_terminals: usize,
    app_tasks: Vec<DisplayTask>,
}

#[derive(Serialize)]
struct DisplayTask {
    task_key: String,
}

impl Display for DisplayTask {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        write!(f, "Task(key: {})", self.task_key)
    }
}

#[actix_web::get("/status")]
pub async fn status() -> impl Responder {
    let app = APP_DATA.read().await;
    let mut tasks: Vec<DisplayTask> = Vec::new();

    for (key, _value) in &app.tasks {
        tasks.push(DisplayTask {
            task_key: key.clone(),
        });
    }

    let status = Status {
        project: app.running_project(),
        task: app.running_task_name(),
        num_terminals: app.terminal_count(),
        app_tasks: tasks,
    };

    HttpResponse::Ok()
        .content_type(ContentType::json())
        .json(status)
}
