use {
    std::{ptr, rc::Rc},
    boa_engine::{
        context::{
            Clock,
            time::JsInstant,
        },
        Context, Source,
    },
    fx_sdk::{handler, HttpRequest, HttpResponse, StatusCode},
};

#[handler]
pub async fn http(mut req: HttpRequest) -> HttpResponse {
    if req.uri().path() != "/js/eval" {
        return json_error(StatusCode::NOT_FOUND, "not found");
    }

    let body = match req.body() {
        Some(body) => body.read_all().await.unwrap_or_default(),
        None => Vec::new(),
    };
    let code = String::from_utf8(body).unwrap_or_default();

    let mut context = new_context();
    match eval_to_json(&mut context, &code) {
        Ok(value) => json_response(StatusCode::OK, value),
        Err(err) => json_error(StatusCode::BAD_REQUEST, err),
    }
}

fn new_context() -> Context {
    Context::builder()
        .clock(Rc::new(FxClock))
        .build()
        .unwrap()
}

fn eval_to_json(context: &mut Context, code: &str) -> Result<serde_json::Value, String> {
    let value = context.eval(Source::from_bytes(code)).map_err(|err| err.to_string())?;
    Ok(value.to_json(context).map_err(|err| err.to_string())?.unwrap_or(serde_json::Value::Null))
}

fn json_response(status: StatusCode, value: serde_json::Value) -> HttpResponse {
    HttpResponse::new()
        .with_status(status)
        .with_header("content-type".parse().unwrap(), "application/json".parse().unwrap())
        .with_body(serde_json::to_string(&value).unwrap())
}

fn json_error(status: StatusCode, error: impl Into<String>) -> HttpResponse {
    json_response(status, serde_json::json!({ "error": error.into() }))
}

struct FxClock;

impl Clock for FxClock {
    fn now(&self) -> JsInstant {
        let millis = fx_sdk::now().to_datetime().timestamp_millis();
        JsInstant::new((millis / 1000) as u64, ((millis % 1000) * 1_000_000) as u32)
    }

    fn system_time_millis(&self) -> i64 {
        fx_sdk::now().to_datetime().timestamp_millis()
    }
}

#[unsafe(no_mangle)]
pub unsafe fn __getrandom_v03_custom(dest: *mut u8, len: usize) -> Result<(), getrandom::Error> {
    let bytes = fx_sdk::random(len as u64).map_err(|_| getrandom::Error::UNEXPECTED)?;
    unsafe { ptr::copy_nonoverlapping(bytes.as_ptr(), dest, len) };
    Ok(())
}
