use actix_service::Service;
use actix_web::{
    middleware::{NormalizePath, OriginalPath},
    test::{init_service, TestRequest},
    web, App, HttpMessage, HttpResponse,
};
use divan::Bencher;

fn main() {
    divan::main();
}

// Already-canonical path: normalization must be allocation-free on the hot path.
#[divan::bench]
fn normalize_canonical_path(b: Bencher<'_, '_>) {
    let rt = actix_rt::System::new();
    let app = rt.block_on(init_service(
        App::new()
            .wrap(NormalizePath::trim())
            .service(web::resource("/v1/orders").to(HttpResponse::Ok)),
    ));

    b.with_inputs(|| TestRequest::with_uri("/v1/orders").to_request())
        .bench_local_values(|req| {
            let res = rt.block_on(app.call(req)).unwrap();
            assert!(res.status().is_success());
            assert!(res.request().extensions().get::<OriginalPath>().is_none());
        });
}

// Path requiring slash merging and trailing-slash trim, including a query string.
#[divan::bench]
fn normalize_merged_path(b: Bencher<'_, '_>) {
    let rt = actix_rt::System::new();
    let app = rt.block_on(init_service(
        App::new()
            .wrap(NormalizePath::trim())
            .service(web::resource("/v1/orders").to(HttpResponse::Ok)),
    ));

    b.with_inputs(|| TestRequest::with_uri("//v1////orders//?sig=abc").to_request())
        .bench_local_values(|req| {
            let res = rt.block_on(app.call(req)).unwrap();
            assert!(res.status().is_success());
            assert_eq!(
                res.request()
                    .extensions()
                    .get::<OriginalPath>()
                    .unwrap()
                    .as_str(),
                "//v1////orders//?sig=abc"
            );
        });
}
