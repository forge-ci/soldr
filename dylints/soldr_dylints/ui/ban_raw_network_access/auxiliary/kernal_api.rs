pub mod http {
    pub struct Client;
    pub struct Response;

    impl Client {
        pub fn new() -> Self {
            Self
        }

        pub fn execute(&self) -> Response {
            Response
        }
    }

    impl Response {
        pub fn next_chunk(&self) {}
    }
}
