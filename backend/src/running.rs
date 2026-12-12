use actix_web::http::header::ContentType;
use actix_web::{HttpResponse, Responder, web};

use kaja_html_macro::html;

use crate::app::APP_DATA;
use crate::branch::{current_branch_or_label, latest_commit_or_empty};
use crate::logs::latest_metadata_for_project_action;
use crate::runner::ProjectGetParams;

#[actix_web::get("/running")]
pub async fn running(params: web::Query<ProjectGetParams>) -> impl Responder {
    let branch = current_branch_or_label(params.project.as_str());
    let latest_commit = latest_commit_or_empty(params.project.as_str());
    let latest_built_commit = latest_metadata_for_project_action(params.project.as_str(), "")
        .map(|metadata| metadata.latest_built_commit)
        .unwrap_or_default();

    let content = html! {{
        <!doctype html>
        <html lang="en">
            <head>
                <meta charset="UTF-8" />
                <meta name="viewport" content="width=device-width, initial-scale=1.0" />
                <title>CI</title>
                <script type="module" src="pkg/main.js" defer></script>
                <link rel="stylesheet" href="pkg/styles.css" />
            </head>

            <body>
                <nav class="top-bar" aria-label="Primary">
                    <a class="top-bar-link" href="/">Home</a>

                    <a class="top-bar-link"
                        href="#"
                        data-project="$(params.project)"
                        onclick="startTaskWithCommand('running-log-console', this.dataset.project)">
                        Connect
                    </a>

                    <a class="top-bar-link"
                        href="#"
                        data-project="$(params.project)"
                        onclick="abort(this.dataset.project)">
                        Abort
                    </a>
                </nav>

                <console-component
                    id="running-log-console"
                    project="$(params.project)"
                    action="LOG_RUNNING"
                    branch="$branch"
                    latest_commit="$latest_commit"
                    latest_built_commit="$latest_built_commit"
                ></console-component>

            </body>
        </html>
    }};

    HttpResponse::Ok()
        .content_type(ContentType::html())
        .body(content)
}

#[actix_web::get("/running/task")]
pub async fn running_task(params: web::Query<ProjectGetParams>) -> impl Responder {
    let task_key = APP_DATA
        .read()
        .await
        .running_task_key_for_project(params.project.as_str());

    HttpResponse::Ok().json(serde_json::json!({
        "ok": true,
        "task_key": task_key,
    }))
}
