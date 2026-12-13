use super::*;
use assert_matches::assert_matches;
use base64::Engine;
use base64::engine::general_purpose::STANDARD;
use futures::SinkExt;
use image::ImageEncoder;
use image::codecs::png::CompressionType;
use image::codecs::png::FilterType;
use image::codecs::png::PngEncoder;
use pretty_assertions::assert_eq;
use serde_json::json;
use tokio_tungstenite::WebSocketStream;
use tokio_tungstenite::tungstenite::protocol::Role;

const TIMEOUT: Duration = Duration::from_secs(3);

#[tokio::test]
async fn replay_respects_peer_message_limit_and_compresses_inline_png_losslessly() {
    const PEER_LIMIT: usize = 128 * 1024;
    let pixels = [25, 50, 75, 0, 100, 125, 150, 255].repeat(128 * 64);
    let mut png = Vec::new();
    PngEncoder::new_with_quality(
        &mut png,
        CompressionType::Uncompressed,
        FilterType::NoFilter,
    )
    .write_image(&pixels, 128, 128, image::ExtendedColorType::Rgba8)
    .unwrap();
    let png_url = format!("data:image/png;base64,{}", STANDARD.encode(png));

    let (client_io, peer_io) = tokio::io::duplex(64 * 1024);
    let client = WebSocketStream::from_raw_socket(client_io, Role::Client, None).await;
    let mut client = WsStream::with_socket(client, Some(PEER_LIMIT), None);
    let mut peer = WebSocketStream::from_raw_socket(peer_io, Role::Server, None).await;
    let first = json!({"type": "message", "role": "user", "content": [
        {"type": "input_text", "text": "a".repeat(80 * 1024)}
    ]});
    let second_text = json!({"type": "input_text", "text": "b".repeat(80 * 1024)});
    let request = json!({"type": "response.create", "previous_response_id": "resp_prior", "input": [
        first,
        {"type": "message", "role": "user", "content": [
            second_text, {"type": "input_image", "image_url": png_url, "detail": "original"}
        ]},
    ]});
    let (tx, mut events) = mpsc::channel(8);
    let mut completion = None;
    let timing = ResponsesWebsocketTimingLogContext::default();
    let response = run(
        &mut client,
        tx,
        WsRequestText {
            text: request.to_string().into(),
            private: false,
        },
        TIMEOUT,
        None,
        None,
        &timing,
        std::future::pending(),
        &mut completion,
    );
    let serve = async {
        for (index, id) in ["resp_preload", "resp_final"].into_iter().enumerate() {
            let text = peer.next().await.unwrap().unwrap().into_text().unwrap();
            assert!(text.len() <= PEER_LIMIT);
            let batch: Value = serde_json::from_str(&text).unwrap();
            assert_eq!(batch["type"], "response.create");
            assert_eq!(batch["input"].as_array().unwrap().len(), 1);
            if index == 0 {
                assert_eq!(batch["generate"], false);
                assert_eq!(batch["previous_response_id"], "resp_prior");
                assert_eq!(batch["input"][0], first);
            } else {
                assert!(batch.get("generate").is_none());
                assert_eq!(batch["previous_response_id"], "resp_preload");
                let content = &batch["input"][0]["content"];
                assert_eq!(content[0], second_text);
                assert_eq!(content[1]["detail"], "original");
                let url = content[1]["image_url"].as_str().unwrap();
                let webp = STANDARD
                    .decode(url.strip_prefix("data:image/webp;base64,").unwrap())
                    .unwrap();
                assert!(url.len() < png_url.len());
                let decoded = image::load_from_memory(&webp).unwrap().into_rgba8();
                assert_eq!(decoded.dimensions(), (128, 128));
                assert_eq!(decoded.as_raw(), &pixels);
            }
            let completed = json!({"type": "response.completed", "response": {"id": id}});
            peer.send(Message::Text(completed.to_string().into()))
                .await
                .unwrap();
        }
    };
    let (result, ()) = tokio::time::timeout(TIMEOUT, async { tokio::join!(response, serve) })
        .await
        .expect("replay should complete within the deadline");
    result.unwrap();
    assert_matches!(events.recv().await.unwrap().unwrap(), ResponseEvent::Completed { response_id, .. } if response_id == "resp_final");
    assert!(events.recv().await.is_none());
}
