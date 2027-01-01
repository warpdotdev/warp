use std::sync::Arc;

use ai_types::AmbientAgentTaskId;
use futures::executor::block_on;
use serde_json::{Value, json};
use warp_server_client::base_client::CLOUD_AGENT_ID_HEADER;
use warpui::r#async::executor::Background;

use super::connect;
use crate::server::server_api::ServerApiProvider;

#[test]
#[serial_test::serial]
fn confirms_batches_sent_before_the_sender_is_dropped() {
    let task_id: AmbientAgentTaskId = "550e8400-e29b-41d4-a716-446655440915".parse().unwrap();
    let (confirmed_tx, confirmed) = async_channel::unbounded::<Value>();
    let request = {
        let mut server = warp_core::channel::ChannelState::mock_server();
        server
            .mock("POST", "/api/v1/harness-support/inputs/delivered")
            .match_header(CLOUD_AGENT_ID_HEADER, task_id.to_string().as_str())
            .with_status(200)
            .with_body_from_request(move |request| {
                let body = serde_json::from_slice(request.body().unwrap()).unwrap();
                let _ = confirmed_tx.try_send(body);
                Vec::new()
            })
            .expect(2)
            .create()
    };
    let background = Arc::new(Background::new(1, |_| "followup-delivery-test".to_string()));

    let delivered = connect(
        ServerApiProvider::new_for_test().get(),
        task_id,
        &background,
    );
    for id in ["first", "second"] {
        delivered.try_send(vec![id.to_owned()]).unwrap();
    }
    drop(delivered);

    for id in ["first", "second"] {
        assert_eq!(
            block_on(confirmed.recv()).unwrap()["followup_ids"],
            json!([id])
        );
    }
    request.assert();
}
