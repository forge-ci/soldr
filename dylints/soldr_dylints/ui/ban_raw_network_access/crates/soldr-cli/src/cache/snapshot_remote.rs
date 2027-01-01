pub fn publish() {
    let client = kernal_api::http::Client::new();
    let _ = client.execute();
}
