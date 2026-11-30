use std::time::Duration;

use base64::{Engine, engine::general_purpose::STANDARD};
use hmac::{Hmac, Mac};
use lettre::message::{
    Mailbox, Message as Email, SinglePart,
    header::{ContentTransferEncoding, ContentType},
};
use lettre::transport::smtp::{
    Error,
    authentication::{Credentials, Mechanism},
    client::{AsyncSmtpConnection, TlsParameters},
    commands::{Data, Ehlo, Mail, Rcpt},
    extension::{ClientId, Extension, MailBodyParameter, MailParameter},
};
use serde_json::Value;
use tokio::time::timeout;

use super::super::{Failure, Message};

enum Phase {
    Connect,
    Auth,
    Sender,
    Recipient,
    Content,
}

impl Phase {
    fn classify(&self, error: &Error) -> Failure {
        use rumqttc::tokio_rustls::rustls::Error as TlsError;
        let mut source = std::error::Error::source(error);
        while let Some(cause) = source {
            if matches!(
                cause.downcast_ref::<TlsError>(),
                Some(TlsError::InvalidCertificate(_))
            ) {
                return Failure::adapter("smtp_certificate_invalid", false);
            }
            source = cause.source();
        }
        if error.status().is_some() {
            return match self {
                Self::Auth => Failure::adapter("smtp_authentication_failed", false),
                Self::Sender => Failure::adapter("smtp_sender_rejected", false),
                Self::Recipient => {
                    Failure::adapter("smtp_recipient_rejected", error.is_transient())
                }
                _ => Failure::adapter("smtp_provider_rejected", error.is_transient()),
            };
        }
        if error.is_client() {
            return Failure::adapter("smtp_feature_unsupported", false);
        }
        if error.is_response() {
            return Failure::adapter("smtp_protocol_failed", true);
        }
        self.io()
    }

    fn io(&self) -> Failure {
        if matches!(self, Self::Connect | Self::Auth) {
            Failure::adapter("smtp_connection_failed", true)
        } else {
            Failure::adapter("smtp_delivery_unknown", true)
        }
    }
}

async fn operation<T>(
    period: Duration,
    phase: Phase,
    call: impl Future<Output = Result<T, Error>>,
) -> Result<T, Failure> {
    timeout(period, call)
        .await
        .map_err(|_| phase.io())?
        .map_err(|error| phase.classify(&error))
}

async fn authenticate(
    client: &mut AsyncSmtpConnection,
    greeting: &ClientId,
    username: &str,
    password: &str,
    period: Duration,
) -> Result<(), Failure> {
    let ehlo = operation(
        period,
        Phase::Connect,
        client.command(Ehlo::new(greeting.clone())),
    )
    .await?;
    let advertised = ehlo
        .message()
        .filter_map(|line| {
            let line = line.trim().to_ascii_uppercase();
            line.strip_prefix("AUTH ")
                .or_else(|| line.strip_prefix("AUTH="))
                .map(str::to_owned)
        })
        .flat_map(|value| {
            value
                .split_ascii_whitespace()
                .map(str::to_owned)
                .collect::<Vec<_>>()
        })
        .collect::<Vec<_>>();
    let mut failed = None;
    if advertised.iter().any(|mechanism| mechanism == "CRAM-MD5") {
        let exchange = async {
            let challenge = client.command("AUTH CRAM-MD5\r\n").await?;
            if challenge.has_code(235) {
                return Ok(Some(challenge));
            }
            if !challenge.has_code(334) {
                return Ok(None);
            }
            let Some(bytes) = challenge
                .message()
                .next()
                .and_then(|value| STANDARD.decode(value.trim()).ok())
            else {
                return client.command("*\r\n").await.map(|_| None);
            };
            let mut mac =
                Hmac::<md5::Md5>::new_from_slice(password.as_bytes()).expect("SMTP CRAM key");
            mac.update(&bytes);
            let hex = format!("{:x}", mac.finalize().into_bytes());
            let response = STANDARD.encode(format!("{username} {hex}"));
            client.command(format!("{response}\r\n")).await.map(Some)
        };
        match timeout(period, exchange)
            .await
            .map_err(|_| Phase::Auth.io())?
        {
            Ok(Some(reply)) if reply.has_code(235) => return Ok(()),
            Err(error) if error.status().map(u16::from) == Some(503) => return Ok(()),
            Err(error) if error.status().is_some() => failed = Some(Phase::Auth.classify(&error)),
            Err(error) => return Err(Phase::Auth.classify(&error)),
            _ => failed = Some(Failure::adapter("smtp_authentication_failed", false)),
        }
    }
    let credentials = Credentials::new(username.to_owned(), password.to_owned());
    for mechanism in [Mechanism::Plain, Mechanism::Login] {
        if client
            .server_info()
            .get_auth_mechanism(&[mechanism])
            .is_none()
        {
            continue;
        }
        match timeout(period, client.auth(&[mechanism], &credentials))
            .await
            .map_err(|_| Phase::Auth.io())?
        {
            Ok(response) if response.has_code(235) => return Ok(()),
            Err(error) if error.status().map(u16::from) == Some(503) => return Ok(()),
            Err(error) if error.status().is_some() => failed = Some(Phase::Auth.classify(&error)),
            Err(error) => return Err(Phase::Auth.classify(&error)),
            _ => failed = Some(Failure::adapter("smtp_authentication_failed", false)),
        }
    }
    Err(failed.unwrap_or_else(|| Failure::adapter("smtp_feature_unsupported", false)))
}

fn required<'a>(settings: &'a Value, key: &str, code: &'static str) -> Result<&'a str, Failure> {
    settings[key]
        .as_str()
        .map(str::trim)
        .filter(|value| !value.is_empty())
        .ok_or_else(|| Failure::adapter(code, false))
}

pub(super) async fn send(message: &Message<'_>) -> Result<String, Failure> {
    let settings = &message.delivery.settings;
    let host = required(settings, "host", "smtp_host_invalid")?;
    let port = settings["port"]
        .as_u64()
        .and_then(|value| u16::try_from(value).ok())
        .filter(|port| *port != 0)
        .ok_or_else(|| Failure::adapter("smtp_port_invalid", false))?;
    let sender = required(settings, "from_address", "smtp_from_address_invalid")?;
    let security = required(settings, "security", "smtp_security_invalid")?;
    let period = settings
        .get("timeout_seconds")
        .map_or(Some(20.0), Value::as_f64)
        .filter(|value| (1.0..=60.0).contains(value))
        .map(Duration::from_secs_f64)
        .ok_or_else(|| Failure::adapter("smtp_timeout_invalid", false))?;
    let tls = match security {
        "plain" => None,
        "ssl" | "starttls" => Some(
            TlsParameters::new(host.to_owned())
                .map_err(|_| Failure::adapter("smtp_certificate_invalid", false))?,
        ),
        _ => return Err(Failure::adapter("smtp_security_invalid", false)),
    };
    let invalid_recipient = || Failure::adapter("smtp_recipient_invalid", false);
    if message.delivery.targets.is_empty() {
        return Err(invalid_recipient());
    }
    let invalid_sender = || Failure::adapter("smtp_sender_rejected", false);
    let sender = sender.parse::<Mailbox>().map_err(|_| invalid_sender())?;
    let id = format!("<{}@al1s.local>", message.delivery.id);
    let mut builder = Email::builder()
        .from(sender)
        .subject(message.title)
        .message_id(Some(id.clone()));
    for recipient in &message.delivery.targets {
        if !recipient.contains('@') {
            return Err(invalid_recipient());
        }
        builder = builder.to(recipient.trim().parse().map_err(|_| invalid_recipient())?);
    }
    let username = match settings.get("username") {
        None | Some(Value::Null) => "",
        Some(value) => value
            .as_str()
            .ok_or_else(|| Failure::adapter("smtp_username_invalid", false))?
            .trim(),
    };
    let credentials = if username.is_empty() {
        None
    } else {
        let secret = message
            .secret
            .as_deref()
            .filter(|value| !value.is_empty())
            .ok_or_else(|| Failure::adapter("smtp_password_missing", false))?;
        Some(secret)
    };
    let email = builder
        .singlepart(
            SinglePart::builder()
                .header(ContentType::TEXT_PLAIN)
                .header(ContentTransferEncoding::QuotedPrintable)
                .body(message.body.clone()),
        )
        .map_err(|_| invalid_sender())?;
    let greeting = ClientId::Domain("al1s.local".to_owned());
    let mut client = operation(
        period,
        Phase::Connect,
        AsyncSmtpConnection::connect_tokio1(
            (host, port),
            Some(period),
            &greeting,
            if security == "ssl" { tls.clone() } else { None },
            None,
        ),
    )
    .await?;
    if security == "starttls" {
        if !client.can_starttls() {
            return Err(Failure::adapter("smtp_feature_unsupported", false));
        }
        operation(
            period,
            Phase::Connect,
            client.starttls(tls.expect("STARTTLS parameters"), &greeting),
        )
        .await?;
    }
    if let Some(password) = credentials {
        authenticate(&mut client, &greeting, username, password, period).await?;
    }
    let envelope = email.envelope();
    let mut parameters = Vec::new();
    if envelope
        .from()
        .into_iter()
        .chain(envelope.to())
        .any(|address| !address.user().is_ascii() || !address.domain().is_ascii())
    {
        if !client
            .server_info()
            .supports_feature(Extension::SmtpUtfEight)
        {
            return Err(Failure::adapter("smtp_feature_unsupported", false));
        }
        parameters.push(MailParameter::SmtpUtfEight);
    }
    let formatted = email.formatted();
    if !formatted.is_ascii() {
        if !client
            .server_info()
            .supports_feature(Extension::EightBitMime)
        {
            return Err(Failure::adapter("smtp_feature_unsupported", false));
        }
        parameters.push(MailParameter::Body(MailBodyParameter::EightBitMime));
    }
    let reply = operation(
        period,
        Phase::Sender,
        client.command(Mail::new(envelope.from().cloned(), parameters)),
    )
    .await?;
    if !reply.has_code(250) {
        return Err(Failure::adapter("smtp_sender_rejected", false));
    }
    for recipient in envelope.to() {
        let reply = operation(
            period,
            Phase::Recipient,
            client.command(Rcpt::new(recipient.clone(), vec![])),
        )
        .await?;
        if !reply.has_code(250) && !reply.has_code(251) {
            return Err(invalid_recipient());
        }
    }
    let reply = operation(period, Phase::Content, client.command(Data)).await?;
    if !reply.has_code(354) {
        return Err(Failure::adapter("smtp_provider_rejected", false));
    }
    let reply = operation(period, Phase::Content, client.message(&formatted)).await?;
    if !reply.has_code(250) {
        return Err(Failure::adapter("smtp_provider_rejected", false));
    }
    let _ = timeout(Duration::from_secs(1), client.quit()).await;
    Ok(id)
}
