use async_trait::async_trait;
use futures::StreamExt;
use orbit_core::{DeviceId, DeviceKey, ErrorCode, OrbitError};
use orbit_net::{Handler, OrbitClient, PeerInfo, ResponseSink, Server};
use orbit_proto::{request, response, LogLine, Pong, Request, RpcResult};
use std::collections::HashSet;
use std::sync::{Arc, Mutex};

struct TestHandler {
    name: String,
}

#[async_trait]
impl Handler for TestHandler {
    async fn handle(&self, peer: PeerInfo, req: Request, mut out: ResponseSink) {
        match req.kind {
            Some(request::Kind::Ping(_)) => {
                let _ = out
                    .send_kind(response::Kind::Pong(Pong {
                        node_name: self.name.clone(),
                        device_id: peer.device_id.0.clone(),
                        ..Default::default()
                    }))
                    .await;
            }
            Some(request::Kind::TailLogs(t)) => {
                for i in 0..t.lines {
                    let l = LogLine {
                        service: t.service.clone(),
                        ts_unix_ms: i as i64,
                        stream: "stdout".into(),
                        line: format!("line {i}"),
                    };
                    if out.send_kind(response::Kind::LogLine(l)).await.is_err() {
                        return;
                    }
                }
            }
            Some(request::Kind::Rpc(r)) if r.method == "enroll.join" => {
                let _ = out
                    .send_kind(response::Kind::RpcResult(RpcResult {
                        result_json: format!("{{\"enrolled\":{}}}", peer.enrolled),
                    }))
                    .await;
            }
            Some(request::Kind::Rpc(r)) if r.method == "fail" => {
                let _ = out
                    .error(&OrbitError::approval_required("ap1", "needs approval"))
                    .await;
            }
            Some(request::Kind::Rpc(r)) => {
                let _ = out
                    .send_kind(response::Kind::RpcResult(RpcResult {
                        result_json: r.params_json,
                    }))
                    .await;
            }
            _ => {
                let _ = out.error(&OrbitError::invalid("unsupported")).await;
            }
        }
    }
}

#[tokio::test]
async fn two_endpoints_talk() {
    let server_key = DeviceKey::generate();
    let good = DeviceKey::generate();
    let bad = DeviceKey::generate();
    let allowed: Arc<Mutex<HashSet<DeviceId>>> =
        Arc::new(Mutex::new([good.id()].into_iter().collect()));

    let server = Arc::new(Server::bind(&server_key, "127.0.0.1:0".parse().unwrap()).unwrap());
    let addr = server.local_addr().to_string();
    let a = allowed.clone();
    let s = server.clone();
    tokio::spawn(async move {
        s.serve(
            Arc::new(TestHandler { name: "srv".into() }),
            Arc::new(move |id: &DeviceId| a.lock().unwrap().contains(id)),
        )
        .await;
    });

    // Enrolled client, pinned to the server's id.
    let client = OrbitClient::new(&good).unwrap();
    let conn = client.connect(&addr, Some(&server_key.id())).await.unwrap();
    assert_eq!(conn.peer(), &server_key.id());
    let pong = conn.ping().await.unwrap();
    assert_eq!(pong.node_name, "srv");
    assert_eq!(
        pong.device_id,
        good.id().0,
        "server sees the client's device id"
    );

    let v = conn.rpc("echo", serde_json::json!({"x": 1})).await.unwrap();
    assert_eq!(v, serde_json::json!({"x": 1}));

    let err = conn.rpc("fail", serde_json::json!({})).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::ApprovalRequired);
    assert_eq!(err.data["approval_id"], "ap1");

    // Streaming.
    let lines: Vec<_> = conn
        .tail_logs("svc", 50, false)
        .await
        .unwrap()
        .collect()
        .await;
    assert_eq!(lines.len(), 50);
    assert_eq!(lines[49].as_ref().unwrap().line, "line 49");

    // Wrong pin is rejected.
    let wrong = DeviceKey::generate().id();
    assert!(client.connect(&addr, Some(&wrong)).await.is_err());

    // Unenrolled peer: ping and enroll.join only.
    let stranger = OrbitClient::new(&bad).unwrap();
    let sconn = stranger.connect(&addr, None).await.unwrap();
    assert!(sconn.ping().await.is_ok());
    let r = sconn
        .rpc("enroll.join", serde_json::json!({}))
        .await
        .unwrap();
    assert_eq!(r["enrolled"], false);
    let err = sconn.rpc("echo", serde_json::json!({})).await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Unauthenticated);
    let err = sconn.list_services().await.unwrap_err();
    assert_eq!(err.code, ErrorCode::Unauthenticated);

    // Enrollment takes effect on the same connection.
    allowed.lock().unwrap().insert(bad.id());
    assert_eq!(
        sconn.rpc("echo", serde_json::json!(2)).await.unwrap(),
        serde_json::json!(2)
    );

    // Peer wrapper: first address dead, second works.
    let peer = orbit_net::Peer::new(
        client.clone(),
        vec!["127.0.0.1:1".into(), addr.clone()],
        Some(server_key.id()),
    );
    assert!(peer.conn().await.unwrap().ping().await.is_ok());
    assert!(peer.is_connected());
    server.close();
}
