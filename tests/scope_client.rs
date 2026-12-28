mod support;

use embarch_core_client::scope::ScopeAnswer;
use embarch_core_client::{CoreClient, CoreConfig};
use serde_json::json;
use support::{Behavior, MockCore};

fn client(mock: &MockCore) -> CoreClient {
    let cfg: CoreConfig = serde_json::from_value(json!({ "token": "t", "base_url": mock.base_url() })).unwrap();
    CoreClient::new(&cfg).unwrap()
}

#[tokio::test]
async fn a_scope_call_posts_its_body_to_the_action_route_and_parses_json() {
    let mock = MockCore::start(Behavior::json_ok(json!({ "idn": "RIGOL TECHNOLOGIES,MSO5104,SN,1", "trigger_status": "STOP" }))).await;
    let answer = client(&mock).scope_call("bench scope", "measure", &json!({ "item": "VPP", "channel": 2 }), 0).await.unwrap();
    assert_eq!(answer, ScopeAnswer::Json(json!({ "idn": "RIGOL TECHNOLOGIES,MSO5104,SN,1", "trigger_status": "STOP" })));
    let req = &mock.requests()[0];
    assert_eq!(req.route(), ("POST".to_string(), "/instruments/bench%20scope/scope/measure".to_string()));
    assert_eq!(serde_json::from_str::<serde_json::Value>(&req.body_text()).unwrap(), json!({ "item": "VPP", "channel": 2 }));
}

#[tokio::test]
async fn a_png_answer_comes_back_as_bytes_with_its_resource() {
    let mock = MockCore::start(Behavior::ReplyWithHeaders {
        status: 200,
        reason: "OK".into(),
        content_type: "image/png".into(),
        body: "PNG-BYTES".into(),
        headers: vec![("x-embarch-scope-resource".into(), "USB0::0x1AB1::0x0515::SN::INSTR".into())],
    })
    .await;
    let answer = client(&mock).scope_call("scope", "screenshot", &json!({}), 0).await.unwrap();
    assert_eq!(answer, ScopeAnswer::Png { bytes: b"PNG-BYTES".to_vec(), resource: Some("USB0::0x1AB1::0x0515::SN::INSTR".into()) });
}

#[tokio::test]
async fn core_s_refusal_text_surfaces_and_a_bare_404_names_an_older_core() {
    let mock = MockCore::start(Behavior::plain_text_error(409, "Conflict", "no VISA USB instrument matches 1ab1:0515")).await;
    let t = format!("{:#}", client(&mock).scope_call("scope", "identify", &json!({}), 0).await.unwrap_err());
    assert!(t.contains("409") && t.contains("no VISA USB instrument matches"), "{t}");
    let mock = MockCore::start(Behavior::plain_text_error(404, "Not Found", "")).await;
    let t = format!("{:#}", client(&mock).scope_call("scope", "identify", &json!({}), 0).await.unwrap_err());
    assert!(t.contains("predates the scope routes"), "{t}");
}
