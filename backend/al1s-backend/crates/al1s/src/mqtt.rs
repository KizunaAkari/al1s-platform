use std::time::Duration;

use rumqttc::v5::mqttbytes::QoS;
use rumqttc::v5::mqttbytes::v5::{Packet, PubAckReason, SubscribeReasonCode};
use rumqttc::v5::{AsyncClient, Event, EventLoop, MqttOptions};
use rumqttc::{Outgoing, Transport};
use serde_json::{Value, json};
use tokio::time::{Instant, timeout};
use uuid::Uuid;

const CONTROL: &str = "$CONTROL/dynamic-security/v1";
const RESPONSE: &str = "$CONTROL/dynamic-security/v1/response";
const PUBLISHER: &str = "al1s-platform-publisher";

#[cfg(test)]
#[path = "../../../../../automation-tests/rust/mqtt_transport.rs"]
mod mqtt_contract;

#[derive(Clone)]
pub(crate) struct Broker {
    pub host: String,
    pub port: u16,
    pub transport: Transport,
    pub timeout: Duration,
    pub admin: (String, String),
    pub publisher: (String, String),
}

struct Connection {
    client: AsyncClient,
    events: EventLoop,
}

impl Broker {
    pub(crate) fn transport(tls: bool) -> Result<Transport, &'static str> {
        if !tls {
            return Ok(Transport::Tcp);
        }
        use rumqttc::tokio_rustls::rustls::{ClientConfig, RootCertStore, crypto::ring};
        let mut roots = RootCertStore::empty();
        roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
        if roots.is_empty() {
            return Err("MQTT TLS trust store is empty");
        }
        let config = ClientConfig::builder_with_provider(ring::default_provider().into())
            .with_safe_default_protocol_versions()
            .map_err(|_| "invalid MQTT TLS configuration")?
            .with_root_certificates(roots)
            .with_no_client_auth();
        Ok(Transport::tls_with_config(config.into()))
    }

    fn connect(&self, id: &str, credentials: &(String, String), keepalive: u64) -> Connection {
        let mut options = MqttOptions::new(id, &self.host, self.port);
        options
            .set_credentials(&credentials.0, &credentials.1)
            .set_keep_alive(Duration::from_secs(keepalive))
            .set_clean_start(true)
            .set_max_packet_size(Some(1_048_576));
        options.set_transport(self.transport.clone());
        let (client, events) = AsyncClient::new(options, 4);
        Connection { client, events }
    }

    async fn control(&self, commands: Vec<Value>) -> Result<Vec<Value>, &'static str> {
        let tag = Uuid::new_v4().simple().to_string();
        let mut channel = self.connect(
            &format!("al1s-dynsec-{}", Uuid::new_v4().simple()),
            &self.admin,
            15,
        );
        let expected = commands.len();
        let commands: Vec<_> = commands
            .into_iter()
            .map(|mut command| {
                command["correlationData"] = json!(tag);
                command
            })
            .collect();
        let encoded = json!({"commands": commands}).to_string();
        timeout(self.timeout, async {
            channel
                .client
                .try_subscribe(RESPONSE, QoS::AtLeastOnce)
                .map_err(|_| "MosquittoDynamicSecurityError")?;
            loop {
                if let Event::Incoming(Packet::SubAck(ack)) = channel
                    .events
                    .poll()
                    .await
                    .map_err(|_| "MosquittoDynamicSecurityError")?
                {
                    if ack.return_codes.len() != 1
                        || !matches!(ack.return_codes[0], SubscribeReasonCode::Success(_))
                    {
                        return Err("MosquittoDynamicSecurityError");
                    }
                    break;
                }
            }
            channel
                .client
                .try_publish(CONTROL, QoS::AtLeastOnce, false, encoded)
                .map_err(|_| "MosquittoDynamicSecurityError")?;
            loop {
                if let Event::Incoming(Packet::Publish(packet)) = channel
                    .events
                    .poll()
                    .await
                    .map_err(|_| "MosquittoDynamicSecurityError")?
                    && packet.topic.as_ref() == RESPONSE.as_bytes()
                    && let Ok(response) = serde_json::from_slice::<Value>(&packet.payload)
                    && let Some(items) = response.get("responses").and_then(Value::as_array)
                {
                    let received: Vec<_> = items
                        .iter()
                        .filter(|item| item["correlationData"].as_str() == Some(tag.as_str()))
                        .cloned()
                        .collect();
                    if received.len() == expected {
                        return Ok(received);
                    }
                }
            }
        })
        .await
        .map_err(|_| "MosquittoDynamicSecurityError")?
    }

    async fn assign_role(&self, username: &str, role: &str) -> Result<(), &'static str> {
        let result = self
            .control(vec![json!({"command":"addClientRole","username":username,
            "rolename":role,"priority":1})])
            .await?;
        let error = result[0]["error"].as_str();
        if allowed(error, &["already has"]) {
            return Ok(());
        }
        if error == Some("Internal error") {
            let fetched = self
                .control(vec![json!({"command":"getClient","username":username})])
                .await?;
            if fetched[0]["error"].is_null()
                && fetched[0]["data"]["client"]["roles"]
                    .as_array()
                    .is_some_and(|roles| {
                        roles
                            .iter()
                            .any(|entry| entry["rolename"].as_str() == Some(role))
                    })
            {
                return Ok(());
            }
        }
        Err("MosquittoDynamicSecurityError")
    }

    async fn configure(
        &self,
        credentials: &(String, String),
        client: &str,
        role: &str,
        acls: &[(&str, &str)],
    ) -> Result<(), &'static str> {
        let (username, password) = credentials;
        let mut commands = vec![json!({"command":"createRole","rolename":role})];
        commands.extend(acls.iter().map(|(kind, topic)| {
            json!({"command":"addRoleACL","rolename":role,
            "acltype":kind,"topic":topic,"allow":true,"priority":1})
        }));
        commands.extend([
            json!({"command":"createClient","username":username,"password":password,"clientid":client}),
            json!({"command":"setClientPassword","username":username,"password":password}),
            json!({"command":"setClientId","username":username,"clientid":client}),
            json!({"command":"enableClient","username":username}),
        ]);
        let result = self.control(commands).await?;
        if !result
            .iter()
            .all(|item| allowed(item["error"].as_str(), &["already exists", "already has"]))
        {
            return Err("MosquittoDynamicSecurityError");
        }
        self.assign_role(username, role).await
    }

    pub(crate) async fn revoke(&self, username: &str, role: &str) -> Result<(), &'static str> {
        let result = self
            .control(vec![
                json!({"command":"deleteClient","username":username}),
                json!({"command":"deleteRole","rolename":role}),
            ])
            .await?;
        if result
            .iter()
            .all(|item| allowed(item["error"].as_str(), &["not found", "does not exist"]))
        {
            Ok(())
        } else {
            Err("MosquittoDynamicSecurityError")
        }
    }

    async fn subscribe_terminal(
        &self,
        credentials: &(String, String),
        client: &str,
        role: &str,
        topic: &str,
    ) -> Result<(), &'static str> {
        self.configure(
            credentials,
            client,
            role,
            &[
                ("subscribeLiteral", topic),
                ("unsubscribeLiteral", topic),
                ("publishClientReceive", topic),
            ],
        )
        .await
    }
}

fn allowed(error: Option<&str>, phrases: &[&str]) -> bool {
    error.is_none_or(|error| {
        error.is_empty() || {
            let lower = error.to_ascii_lowercase();
            phrases.iter().any(|phrase| lower.contains(phrase))
        }
    })
}

impl Connection {
    async fn publish(
        &mut self,
        topic: &str,
        body: String,
        deadline: Duration,
    ) -> Result<(), &'static str> {
        timeout(deadline, async {
            self.client
                .try_publish(topic, QoS::AtLeastOnce, false, body)
                .map_err(|_| "MqttPublishError")?;
            let mut expected = None;
            loop {
                match self.events.poll().await.map_err(|_| "MqttPublishError")? {
                    Event::Outgoing(Outgoing::Publish(packet)) => expected = Some(packet),
                    Event::Incoming(Packet::PubAck(ack)) if Some(ack.pkid) == expected => {
                        return if matches!(
                            ack.reason,
                            PubAckReason::Success | PubAckReason::NoMatchingSubscribers
                        ) {
                            Ok(())
                        } else {
                            Err("MqttPublishError")
                        };
                    }
                    _ => continue,
                }
            }
        })
        .await
        .map_err(|_| "MqttPublishError")?
    }
}

pub(crate) struct Publisher {
    broker: Broker,
    channel: Option<Connection>,
    retry_at: Instant,
}

impl Publisher {
    pub(crate) fn new(broker: Broker) -> Self {
        Self {
            broker,
            channel: None,
            retry_at: Instant::now(),
        }
    }

    pub(crate) async fn send(
        &mut self,
        topic: &str,
        hint: Option<&str>,
        body: String,
    ) -> Result<(), &'static str> {
        if Instant::now() < self.retry_at {
            return Err("ConnectionError");
        }
        let result = self.send_ready(topic, hint, body).await;
        if result.is_err() {
            self.reset();
        }
        result
    }

    async fn send_ready(
        &mut self,
        topic: &str,
        hint: Option<&str>,
        body: String,
    ) -> Result<(), &'static str> {
        if self.channel.is_none() {
            self.broker
                .configure(
                    &self.broker.publisher,
                    PUBLISHER,
                    PUBLISHER,
                    &[
                        ("publishClientSend", "al1s/v1/events/#"),
                        ("publishClientSend", "al1s/v1/terminals/+/hints"),
                    ],
                )
                .await?;
            self.channel = Some(self.broker.connect(PUBLISHER, &self.broker.publisher, 30));
        }
        let channel = self.channel.as_mut().expect("publisher connected");
        if let Some(hint) = hint {
            channel
                .publish(topic, body.clone(), self.broker.timeout)
                .await?;
            channel.publish(hint, body, self.broker.timeout).await
        } else {
            channel.publish(topic, body, self.broker.timeout).await
        }
    }

    pub(crate) async fn idle(&mut self, interval: Duration) {
        if let Some(channel) = &mut self.channel {
            let result = timeout(interval, async {
                loop {
                    if let Err(error) = channel.events.poll().await {
                        break Err::<(), _>(error);
                    }
                }
            })
            .await;
            if matches!(result, Ok(Err(_))) {
                self.reset();
            }
        } else {
            tokio::time::sleep(interval).await;
        }
    }

    pub(crate) fn reset(&mut self) {
        self.channel = None;
        self.retry_at = Instant::now() + Duration::from_secs(5);
    }
}
pub(crate) mod session;
