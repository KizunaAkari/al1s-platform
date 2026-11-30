use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::oneshot;

use super::{Broker, CONTROL, Duration, RESPONSE, Transport, Value, json};

fn broker(listener: &TcpListener) -> Broker {
    Broker {
        host: "127.0.0.1".to_owned(),
        port: listener.local_addr().unwrap().port(),
        transport: Transport::Tcp,
        timeout: Duration::from_secs(3),
        admin: ("admin".into(), "test".into()),
        publisher: ("publisher".into(), "test".into()),
    }
}

async fn frame(stream: &mut TcpStream) -> (u8, Vec<u8>) {
    let kind = stream.read_u8().await.unwrap();
    let mut length = 0;
    for shift in [0, 7, 14, 21] {
        let byte = stream.read_u8().await.unwrap();
        length |= usize::from(byte & 0x7f) << shift;
        if byte & 0x80 == 0 {
            assert!(length <= 65536, "test broker input exceeds fixture size");
            let mut contents = vec![0; length];
            stream.read_exact(&mut contents).await.unwrap();
            return (kind, contents);
        }
    }
    panic!("malformed MQTT frame")
}

async fn handshake(listener: TcpListener) -> TcpStream {
    let (mut connection, _) = listener.accept().await.unwrap();
    let (kind, header) = frame(&mut connection).await;
    assert_eq!(kind, 0x10);
    assert_eq!(&header[2..7], b"MQTT\x05");
    connection.write_all(&[0x20, 0x03, 0, 0, 0]).await.unwrap();
    connection
}

fn outgoing_publish(header: u8, contents: &[u8]) -> (&[u8], [u8; 2], &[u8]) {
    assert_eq!(header, 0x32, "QoS 1, non-retained");
    let len = usize::from(u16::from_be_bytes(contents[..2].try_into().unwrap()));
    let id = contents[len + 2..len + 4].try_into().unwrap();
    assert_eq!(contents[len + 4], 0, "fixture expects no properties");
    (&contents[2..len + 2], id, &contents[len + 5..])
}

async fn reply(stream: &mut TcpStream, topic: &str, body: Value) {
    let body = body.to_string().into_bytes();
    let len = 2 + topic.len() + 1 + body.len();
    assert!(len < 16384);
    let mut packet = vec![0x30];
    if len < 128 {
        packet.push(len as u8);
    } else {
        packet.extend([(len as u8 & 0x7f) | 0x80, (len >> 7) as u8]);
    }
    packet.extend((topic.len() as u16).to_be_bytes());
    packet.extend(topic.as_bytes());
    packet.push(0);
    packet.extend(body);
    stream.write_all(&packet).await.unwrap();
}

#[tokio::test]
async fn qos_one_waits_for_a_successful_acknowledgement() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let broker = broker(&listener);
    let (observed, waiting) = oneshot::channel();
    let (allow_ack, release) = oneshot::channel();
    let (completed, wait_for_client) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut stream = handshake(listener).await;
        let (kind, packet) = frame(&mut stream).await;
        let (topic, id, body) = outgoing_publish(kind, &packet);
        assert_eq!(topic, b"al1s/v1/events/fixture.v1");
        assert_eq!(body, b"{}");
        observed.send(()).unwrap();
        release.await.unwrap();
        stream.write_all(&[0x40, 0x02, id[0], id[1]]).await.unwrap();
        let (kind, packet) = frame(&mut stream).await;
        let (_, id, _) = outgoing_publish(kind, &packet);
        stream
            .write_all(&[0x40, 0x03, id[0], id[1], 0x87])
            .await
            .unwrap();
        wait_for_client.await.unwrap();
    });
    let mut channel = broker.connect("fixture", &broker.publisher, 30);
    let mut sent = Box::pin(channel.publish(
        "al1s/v1/events/fixture.v1",
        "{}".to_owned(),
        Duration::from_secs(3),
    ));
    tokio::select! {
        result = &mut sent => panic!("finished before PUBACK: {result:?}"),
        received = waiting => received.unwrap(),
    }
    assert!(
        tokio::time::timeout(Duration::from_millis(30), &mut sent)
            .await
            .is_err()
    );
    allow_ack.send(()).unwrap();
    assert_eq!(sent.await, Ok(()));
    assert_eq!(
        channel
            .publish(
                "al1s/v1/events/fixture.v1",
                "{}".to_owned(),
                Duration::from_secs(3)
            )
            .await,
        Err("MqttPublishError")
    );
    completed.send(()).unwrap();
    server.await.unwrap();
}

#[tokio::test]
async fn dynamic_security_ignores_unrelated_response_correlation() {
    let listener = TcpListener::bind(("127.0.0.1", 0)).await.unwrap();
    let broker = broker(&listener);
    let (completed, wait_for_client) = oneshot::channel();
    let server = tokio::spawn(async move {
        let mut stream = handshake(listener).await;
        let (kind, packet) = frame(&mut stream).await;
        assert_eq!(kind, 0x82);
        assert!(
            packet
                .windows(RESPONSE.len())
                .any(|window| window == RESPONSE.as_bytes())
        );
        stream
            .write_all(&[0x90, 0x04, packet[0], packet[1], 0, 1])
            .await
            .unwrap();
        let (kind, packet) = frame(&mut stream).await;
        let (topic, id, body) = outgoing_publish(kind, &packet);
        assert_eq!(topic, CONTROL.as_bytes());
        let command: Value = serde_json::from_slice(body).unwrap();
        assert_eq!(command["commands"][0]["command"], "getClient");
        let tag = command["commands"][0]["correlationData"].as_str().unwrap();
        stream.write_all(&[0x40, 0x02, id[0], id[1]]).await.unwrap();
        reply(
            &mut stream,
            RESPONSE,
            json!({"responses":[{"correlationData":"wrong","error":"wrong"}]}),
        )
        .await;
        reply(
            &mut stream,
            RESPONSE,
            json!({"responses":[{"correlationData":tag,"data":{"client":{"roles":[]}}}]}),
        )
        .await;
        wait_for_client.await.unwrap();
    });
    let response = broker
        .control(vec![json!({"command":"getClient","username":"fixture"})])
        .await;
    completed.send(()).unwrap();
    server.await.unwrap();
    let response = response.unwrap();
    assert_eq!(response[0]["data"]["client"]["roles"], json!([]));
    assert!(response[0]["error"].is_null());
}
