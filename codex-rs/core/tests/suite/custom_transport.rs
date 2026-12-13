use anyhow::Result;
use codex_model_provider_info::WireApi;
use core_test_support::responses;
use core_test_support::skip_if_no_network;
use core_test_support::test_codex::run_test_with_large_stack;
use core_test_support::test_codex::test_codex;
use wiremock::Mock;
use wiremock::ResponseTemplate;
use wiremock::http::Method;
use wiremock::matchers::method;
use wiremock::matchers::path_regex;

#[test]
fn custom_transport_never_posts_inference_after_websocket_upgrade_failure() -> Result<()> {
    skip_if_no_network!(Ok(()));
    run_test_with_large_stack("custom-transport-http-fallback", verify_no_http_fallback)
}

async fn verify_no_http_fallback() -> Result<()> {
    let server = responses::start_mock_server().await;
    Mock::given(method(Method::GET))
        .and(path_regex(r"/responses$"))
        .respond_with(ResponseTemplate::new(426))
        .expect(1..)
        .mount(&server)
        .await;
    Mock::given(method(Method::POST))
        .and(path_regex(r"/responses$"))
        .respond_with(ResponseTemplate::new(500))
        .expect(0)
        .mount(&server)
        .await;
    let mut builder = test_codex().with_config(|config| {
        config.model_provider.wire_api = WireApi::Responses;
        config.model_provider.supports_websockets = true;
        config.model_provider.request_max_retries = Some(0);
        config.model_provider.stream_max_retries = Some(0);
    });
    let test = Box::pin(builder.build_with_auto_env(&server)).await?;

    Box::pin(test.submit_turn("hello")).await?;
    server.verify().await;
    Ok(())
}
