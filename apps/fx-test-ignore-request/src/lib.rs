use fx_sdk::{handler, HttpRequest, HttpResponse};

#[handler]
pub async fn http(_req: HttpRequest) -> HttpResponse {
    HttpResponse::new().with_body("ignored\n")
}
