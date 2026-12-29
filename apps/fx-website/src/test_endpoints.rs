use {
    std::{collections::HashMap, convert::Infallible, time::Duration},
    serde::Serialize,
    axum::{http::{Uri, HeaderMap, HeaderValue, header}, response::IntoResponse, extract::Path},
    fx_sdk::sleep,
};

pub(crate) mod get {
    use super::*;

    #[derive(Serialize)]
    pub(crate) struct Response {
        headers: HashMap<String, String>,
        url: String,
    }

    pub(crate) async fn handler(url: Uri, headers: HeaderMap) -> impl IntoResponse {
        (
            [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
            serde_json::to_string_pretty(&Response {
                url: request_url(url, &headers),
                headers: headers_into_map(headers),
            }).unwrap(),
        ).into_response()
    }
}

pub(crate) mod post {
    use super::*;

    #[derive(Serialize)]
    pub(crate) struct Response {
        data: String,
        headers: HashMap<String, String>,
        url: String,
    }

    pub(crate) async fn handler(url: Uri, headers: HeaderMap, body: String) -> impl IntoResponse {
        (
            [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
            serde_json::to_string_pretty(&Response {
                data: body,
                url: request_url(url, &headers),
                headers: headers_into_map(headers),
            }).unwrap(),
        ).into_response()
    }
}

pub(crate) mod headers {
    use super::*;

    #[derive(Serialize)]
    pub(crate) struct Response {
        headers: HashMap<String, String>,
    }

    pub(crate) async fn handler(headers: HeaderMap) -> impl IntoResponse {
        (
            [(header::CONTENT_TYPE, HeaderValue::from_static("application/json"))],
            serde_json::to_string_pretty(&Response {
                headers: headers_into_map(headers),
            }).unwrap(),
        ).into_response()
    }
}

pub(crate) mod stream {
    use super::*;

    pub(crate) async fn handler(Path(seconds): Path<u64>) -> impl IntoResponse {
        let seconds = seconds.min(10);
        let ticks = futures::stream::unfold(0, move |index| async move {
            if index >= seconds {
                return None;
            }

            sleep(Duration::from_secs(1)).await.unwrap();

            Some((Ok::<_, Infallible>(format!("tick {}\n", index + 1)), index + 1))
        });

        (
            [(header::CONTENT_TYPE, HeaderValue::from_static("text/event-stream"))],
            axum::body::Body::from_stream(ticks),
        )
    }
}

pub(crate) mod delay {
    use super::*;

    pub(crate) async fn handler(Path(delay): Path<u64>) -> impl IntoResponse {
        sleep(Duration::from_secs(delay.min(10))).await.unwrap();
        "ok.\n"
    }
}

fn headers_into_map(headers: HeaderMap) -> HashMap<String, String> {
    headers.into_iter()
        .filter_map(|(header_name, header_value)| header_name.map(|header_name| {
            (header_name.to_string(), header_value.to_str().unwrap().to_owned())
        }))
        .collect()
}

fn request_url(url: Uri, headers: &HeaderMap) -> String {
    format!(
        "{}{url}",
        headers.get("host")
            .or_else(|| headers.get(":authority"))
            .and_then(|v| v.to_str().ok())
            .unwrap_or("localhost")
            .to_owned()
    )
}
