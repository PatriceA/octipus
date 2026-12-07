//! `GET /octipus-artifact-client.js` (`handleSdk`, src/api/routes/artifact-pages.ts):
//! the artifact SDK script, read from `web/public` under the working
//! directory (`artifactSdkFilePath`), which the front shares with Node.
//! A static file, no state (consistency audit: NATIVE-SAFE). The module gate
//! (`artifacts`) and the artifact-host rule run in the pipeline before this.

use axum::http::{StatusCode, header};
use axum::response::{IntoResponse, Response};

const SDK: &str = "web/public/octipus-artifact-client.js";

/// The script with Node's headers, or Node's plain-text 404 when it is missing.
pub(crate) async fn sdk() -> Response {
    match tokio::fs::read(SDK).await {
        Ok(bytes) => (
            [
                (
                    header::CONTENT_TYPE,
                    "application/javascript; charset=utf-8",
                ),
                (header::CACHE_CONTROL, "public, max-age=300"),
            ],
            // `file.text()`: UTF-8, invalid sequences replaced.
            String::from_utf8_lossy(&bytes).into_owned(),
        )
            .into_response(),
        Err(_) => (
            StatusCode::NOT_FOUND,
            [(header::CONTENT_TYPE, "text/plain;charset=utf-8")],
            "Not found",
        )
            .into_response(),
    }
}
