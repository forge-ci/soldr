pub fn drain() {
    let response = kernal_api::http::Client::new().execute();
    let _ = response.next_chunk();
}
