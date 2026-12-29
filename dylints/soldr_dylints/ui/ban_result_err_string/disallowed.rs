// edition:2021
#![allow(dead_code)]

type StrResult<T> = Result<T, String>;

fn free_result_string() -> Result<u32, String> {
    Ok(1)
}

fn qualified_result_string() -> std::result::Result<(), std::string::String> {
    Ok(())
}

fn aliased_result_string() -> StrResult<bool> {
    Ok(true)
}

async fn async_result_string() -> Result<usize, String> {
    Ok(0)
}

struct Service;

impl Service {
    fn method_result_string(&self) -> Result<(), String> {
        Ok(())
    }
}

trait Worker {
    fn required_result_string(&self) -> Result<(), String>;
}

fn main() {
    let _ = free_result_string();
    let _ = qualified_result_string();
    let _ = aliased_result_string();
    let _ = async_result_string();
    let _ = Service.method_result_string();
}
