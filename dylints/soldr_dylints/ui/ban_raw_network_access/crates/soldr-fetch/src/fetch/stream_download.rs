pub fn send() {
    let _ = kernal_api::http::Client::new().execute().next_chunk();
}
