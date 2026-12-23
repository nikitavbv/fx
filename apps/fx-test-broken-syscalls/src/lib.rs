#[unsafe(no_mangle)]
pub extern "C" fn __fx_handler(_request_resource: u64) -> u64 {
    1
}

#[unsafe(no_mangle)]
pub extern "C" fn _fx_function_response_poll(_resource_id: u64) -> u64 {
    0xFFFF_FFFF
}

#[unsafe(no_mangle)]
pub extern "C" fn _fx_function_response_drop(_resource_id: u64) {}

#[unsafe(no_mangle)]
pub extern "C" fn _fx_http_body_frame_poll(_resource_id: u64) -> u64 {
    0xFFFF_FFFF
}

#[unsafe(no_mangle)]
pub extern "C" fn _fx_http_body_drop(_resource_id: u64) {}

#[unsafe(no_mangle)]
pub extern "C" fn _fx_bytes_drop(_resource_id: u64) {}

#[unsafe(no_mangle)]
pub extern "C" fn _fx_background_task_poll(_resource_id: u64) -> u64 {
    0xFFFF_FFFF
}
