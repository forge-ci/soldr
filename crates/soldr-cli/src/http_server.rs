use kernal_api::http_server::{Request, Response};

pub(crate) fn response(
    status: u16,
    body: impl Into<Vec<u8>>,
    headers: &[(&str, &str)],
) -> Response {
    Response::new(status, body)
        .and_then(|response| {
            headers
                .iter()
                .try_fold(response, |response, (name, value)| {
                    response.with_header(name, value)
                })
        })
        .unwrap_or_default()
}

pub(crate) fn status(code: u16) -> Response {
    response(code, Vec::new(), &[])
}

pub(crate) fn text(code: u16, body: impl Into<Vec<u8>>) -> Response {
    response(code, body, &[("content-type", "text/plain; charset=utf-8")])
}

pub(crate) fn method_not_allowed(allow: &str) -> Response {
    response(405, Vec::new(), &[("allow", allow)])
}

pub(crate) fn query_fields<const N: usize>(
    request: &Request,
    fields: [&str; N],
) -> Result<[Option<String>; N], String> {
    let mut values = [const { None }; N];
    for pair in request.query_pairs() {
        let (name, value) = pair.map_err(|_| "Failed to deserialize query string".to_owned())?;
        let Some(index) = fields.iter().position(|field| *field == name) else {
            continue;
        };
        if values[index].replace(value).is_some() {
            return Err(format!(
                "Failed to deserialize query string: duplicate field `{name}`"
            ));
        }
    }
    Ok(values)
}
