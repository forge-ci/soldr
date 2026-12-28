// edition:2021
#![allow(dead_code)]

#[derive(Debug)]
enum DomainError {
    Failed,
}

fn typed_result() -> Result<String, DomainError> {
    Ok("ok".to_string())
}

fn io_result() -> std::io::Result<String> {
    Ok("ok".to_string())
}

async fn async_typed_result() -> Result<String, DomainError> {
    Ok("ok".to_string())
}

struct Service;

impl Service {
    fn plain_string(&self) -> String {
        String::new()
    }

    fn typed_method(&self) -> Result<(), DomainError> {
        Ok(())
    }
}

trait Worker {
    fn required_typed(&self) -> Result<(), DomainError>;
}

fn main() {
    let _ = typed_result();
    let _ = io_result();
    let _ = async_typed_result();
    let s = Service;
    let _ = s.plain_string();
    let _ = s.typed_method();
}
