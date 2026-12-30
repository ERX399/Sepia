use axum::{
    Router,
    body::{Body, to_bytes},
    extract::ConnectInfo,
    http::{Request, header},
    response::Response,
};
use std::net::SocketAddr;
use tower::ServiceExt;
use tower_http::limit::RequestBodyLimitLayer;

async fn assert_error(response: Response, status: u16, message: &str) {
    assert_eq!(response.status(), status);
    let body = to_bytes(response.into_body(), 1024).await.unwrap();
    let json: serde_json::Value = serde_json::from_slice(&body).unwrap();
    assert_eq!(json["error"]["message"], message);
}

/// Supply valid fields up to, but excluding, the last field's closing boundary.
pub async fn assert_rejections(
    router: Router,
    post: reqwest::RequestBuilder,
    fields: Vec<u8>,
    missing: &str,
) {
    let next_field = [
        fields.as_slice(),
        b"\r\n--upload\r\nContent-Disposition: form-data; name=\"extra\"\r\n\r\nignored\r\n--upload\r\n",
    ]
    .concat();
    let limit = next_field.len();
    let router = router
        .layer(axum::extract::DefaultBodyLimit::disable())
        .layer(RequestBodyLimitLayer::new(limit));
    let post = post
        .header(header::CONTENT_TYPE, "multipart/form-data; boundary=upload")
        .build()
        .unwrap();
    assert!(!post.headers().contains_key(header::CONTENT_LENGTH));
    let request = |body| {
        let mut req = Request::post(post.url().path())
            .extension(ConnectInfo(SocketAddr::from(([127, 0, 0, 1], 1234))))
            .body(body)
            .unwrap();
        req.headers_mut().clone_from(post.headers());
        req
    };

    for prefix in [next_field, fields] {
        let overflow = vec![0; limit + 1 - prefix.len()];
        for (tail, status, message) in [
            (Ok(Vec::new()), 400, "invalid multipart form"),
            (Ok(overflow), 413, "multipart payload too large"),
            (
                Err(std::io::Error::other("read failed")),
                500,
                "failed to read multipart form",
            ),
        ] {
            // Multer drains all ready chunks. A full channel and join! on one
            // task let it block in next_field or field.bytes before the tail.
            let (tx, mut rx) = tokio::sync::mpsc::channel(1);
            tx.try_send(Ok(prefix.clone())).unwrap();
            let body = Body::from_stream(futures_util::stream::poll_fn(move |cx| rx.poll_recv(cx)));
            let (response, ()) = tokio::join!(router.clone().oneshot(request(body)), async move {
                tx.send(tail).await.unwrap()
            });
            assert_error(response.unwrap(), status, message).await;
        }
    }

    let empty = request(Body::from("--upload--\r\n"));
    assert_error(router.clone().oneshot(empty).await.unwrap(), 400, missing).await;

    // With a known length the outer layer rejects before multipart parsing.
    let mut known = request(Body::from(vec![0; limit + 1]));
    known
        .headers_mut()
        .insert(header::CONTENT_LENGTH, (limit + 1).into());
    let response = router.oneshot(known).await.unwrap();
    assert_eq!(response.status(), 413);
    assert!(
        response.headers()[header::CONTENT_TYPE]
            .to_str()
            .unwrap()
            .starts_with("text/plain")
    );
}
