use chrono::Utc;
use serde::Deserialize;
use serde_json::{Map, Value, json};
use sqlx::{PgPool, Postgres, Transaction};
use uuid::Uuid;

use super::{
    DISABLED, Error, FIELDS, MISSING, STALE, event,
    history::{APPLICATION, CONFIGURATION},
    workers,
};
use crate::{secret_cipher::SecretCipher, unicode::strip};

const REPLAY: Error = Error::Conflict(
    "idempotency_key_conflict",
    "Idempotency key was already used with another request",
);
const SECRET_SOURCE: Error =
    Error::Conflict("bot_secret_source_invalid", "Secret source is unavailable");
const RECEIPT: Error = Error::Conflict(
    "bot_receipt_event_conflict",
    "Receipt event was used for another result",
);
const MISSING_APPLICATION: Error =
    Error::Missing("bot_config_application_not_found", "Application not found");

#[derive(Deserialize)]
pub(crate) struct Submit {
    #[serde(default)]
    settings: Map<String, Value>,
    pub secret: Option<String>,
    onebot_service_id: Option<Uuid>,
    retain_secret_from_config_version_id: Option<Uuid>,
}

pub(crate) async fn submit(
    pool: &PgPool,
    cipher: &SecretCipher,
    service: Uuid,
    expected: i128,
    ids: (Uuid, Uuid),
    body: Submit,
    correlation: Uuid,
) -> Result<Value, Error> {
    if body.retain_secret_from_config_version_id.is_some() && body.secret.is_some() {
        return Err(Error::Invalid(
            "bot_secret_source_conflict",
            "Supply a new secret or retain one",
        ));
    }
    let settings = Value::Object(body.settings);
    workers::validate_settings(&settings)?;
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    let sql = format!(
        "SELECT row_version,enabled,kind,desired_config_version_id,{FIELDS} FROM bot_services b
        WHERE id=$1 AND deleted_at IS NULL FOR UPDATE"
    );
    let (version, enabled, kind, desired, current) =
        sqlx::query_as::<_, (i32, bool, String, Option<Uuid>, Value)>(&sql)
            .bind(service)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(MISSING)?;
    let retained = if let Some(source) = body.retain_secret_from_config_version_id {
        let row=sqlx::query_as::<_,(Uuid,String,String)>("SELECT s.id,s.ciphertext,s.key_id FROM bot_config_versions v
            JOIN encrypted_secrets s ON s.id=v.secret_id WHERE v.id=$1 AND v.service_id=$2 AND s.purpose=$3")
            .bind(source).bind(service).bind(format!("bot_service:{service}")).fetch_optional(&mut *tx).await?.ok_or(SECRET_SOURCE)?;
        Some(row)
    } else {
        None
    };
    let sql=format!("SELECT v.service_id,v.secret_id,{CONFIGURATION},s.ciphertext,s.key_id FROM bot_config_versions v
        LEFT JOIN encrypted_secrets s ON s.id=v.secret_id WHERE v.id=$1");
    if let Some((owner, secret_id, existing, encrypted, key_id)) =
        sqlx::query_as::<_, (Uuid, Option<Uuid>, Value, Option<String>, Option<String>)>(&sql)
            .bind(ids.0)
            .fetch_optional(&mut *tx)
            .await?
    {
        if owner != service
            || existing["settings"] != settings
            || existing["onebot_service_id"] != json!(body.onebot_service_id)
        {
            return Err(REPLAY);
        }
        let equivalent = if let Some((id, _, _)) = &retained {
            secret_id == Some(*id)
        } else {
            decrypt(cipher, encrypted.as_deref(), key_id.as_deref())?.as_deref()
                == body.secret.as_deref()
        };
        if !equivalent {
            return Err(REPLAY);
        }
        let sql = format!(
            "SELECT {APPLICATION} FROM bot_config_applications h WHERE id=$1 AND config_version_id=$2 AND service_id=$3"
        );
        let application = sqlx::query_scalar::<_, Value>(&sql)
            .bind(ids.1)
            .bind(ids.0)
            .bind(service)
            .fetch_optional(&mut *tx)
            .await?
            .ok_or(REPLAY)?;
        tx.commit().await?;
        return Ok(json!({"service":current,"version":existing,"application":application}));
    }
    if i128::from(version) != expected {
        return Err(STALE);
    }
    if body
        .retain_secret_from_config_version_id
        .is_some_and(|source| Some(source) != desired)
    {
        return Err(Error::Conflict(
            "stale_bot_config_source",
            "Bot config changed concurrently",
        ));
    }
    if !enabled {
        return Err(DISABLED);
    }
    if let Some(link) = body.onebot_service_id {
        if kind == "onebot_gateway" {
            return Err(Error::Invalid(
                "onebot_config_cannot_reference_gateway",
                "OneBot gateway config cannot reference another gateway",
            ));
        }
        let (kind, enabled) = sqlx::query_as::<_, (String, bool)>(
            "SELECT kind,enabled FROM bot_services WHERE id=$1 AND deleted_at IS NULL",
        )
        .bind(link)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(MISSING)?;
        if kind != "onebot_gateway" || !enabled {
            return Err(Error::Invalid(
                "invalid_onebot_service",
                "Referenced service is not an enabled OneBot gateway",
            ));
        }
    }
    let (secret_id, fingerprint) = match (retained, body.secret) {
        (Some((id, token, key)), _) => {
            let plaintext = cipher
                .decrypt(&token, &key)
                .map_err(|_| Error::Incomplete)?;
            (Some(id), Some(cipher.fingerprint(&plaintext)))
        }
        (None, Some(secret)) => {
            if secret.is_empty() {
                return Err(Error::Invalid(
                    "invalid_bot_secret",
                    "Bot secret is invalid",
                ));
            }
            let id = Uuid::new_v4();
            sqlx::query("INSERT INTO encrypted_secrets (id,purpose,ciphertext,key_id,row_version,created_at,updated_at)
                VALUES($1,$2,$3,$4,1,$5,$5)").bind(id).bind(format!("bot_service:{service}")).bind(cipher.encrypt(&secret))
                .bind(&cipher.key_id).bind(now).execute(&mut *tx).await?;
            (Some(id), Some(cipher.fingerprint(&secret)))
        }
        (None, None) => (None, None),
    };
    let hash = al1s_maa::manifest_hash(
        &json!({"settings":settings,"onebot_service_id":body.onebot_service_id,"secret_fingerprint":fingerprint}),
    );
    let sql=format!("INSERT INTO bot_config_versions AS v (id,service_id,version_no,settings,secret_id,onebot_service_id,config_hash,created_at)
        VALUES($1,$2,(SELECT COALESCE(max(version_no),0)+1 FROM bot_config_versions WHERE service_id=$2),$3,$4,$5,$6,$7)
        ON CONFLICT (id) DO NOTHING RETURNING {CONFIGURATION}");
    let configuration = sqlx::query_scalar::<_, Value>(&sql)
        .bind(ids.0)
        .bind(service)
        .bind(settings)
        .bind(secret_id)
        .bind(body.onebot_service_id)
        .bind(&hash)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await?
        .ok_or(REPLAY)?;
    let sql=format!("UPDATE bot_services b SET desired_config_version_id=$2,row_version=row_version+1,updated_at=$3
        WHERE id=$1 RETURNING {FIELDS}");
    let updated = sqlx::query_scalar::<_, Value>(&sql)
        .bind(service)
        .bind(ids.0)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
    let sql=format!("INSERT INTO bot_config_applications AS h (id,service_id,config_version_id,status,requested_at,row_version)
        VALUES($1,$2,$3,'pending',$4,1) RETURNING {APPLICATION}");
    let applied = sqlx::query_scalar::<_, Value>(&sql)
        .bind(ids.1)
        .bind(service)
        .bind(ids.0)
        .bind(now)
        .fetch_one(&mut *tx)
        .await?;
    event(&mut tx,"bot.config.requested.v1","bot_service",service,correlation,now,
        json!({"service_id":service,"config_version_id":ids.0,"application_id":ids.1,"version_no":configuration["version_no"],"config_hash":hash})).await?;
    tx.commit().await?;
    Ok(json!({"service":updated,"version":configuration,"application":applied}))
}

pub(crate) async fn pending(
    pool: &PgPool,
    cipher: &SecretCipher,
    authorization: &str,
) -> Result<Option<Value>, Error> {
    let worker = workers::authorized(pool, authorization).await?;
    let mut tx = pool.begin().await?;
    workers::lock(&mut tx, &worker, false).await?;
    let current=sqlx::query_as::<_,(Value,Option<String>,Option<String>)>("SELECT jsonb_build_object('application_id',a.id,
        'application_row_version',a.row_version,'config_version_id',v.id,'version_no',v.version_no,'service_id',v.service_id,
        'settings',v.settings,'onebot_service_id',v.onebot_service_id,'linked_onebot',NULL,'config_hash',v.config_hash),s.ciphertext,s.key_id
        FROM bot_services b JOIN bot_config_applications a ON a.config_version_id=b.desired_config_version_id
        JOIN bot_config_versions v ON v.id=a.config_version_id LEFT JOIN encrypted_secrets s ON s.id=v.secret_id
        WHERE b.id=$1 AND a.service_id=b.id AND a.status='pending'")
        .bind(worker.service).fetch_optional(&mut *tx).await?;
    let value = if let Some((mut response, token, key)) = current {
        response["secret"] = json!(decrypt(cipher, token.as_deref(), key.as_deref())?);
        Some(response)
    } else {
        None
    };
    touch(&mut tx, worker.identity, Utc::now()).await?;
    tx.commit().await?;
    Ok(value)
}

fn decrypt(
    cipher: &SecretCipher,
    token: Option<&str>,
    key: Option<&str>,
) -> Result<Option<String>, Error> {
    match (token, key) {
        (Some(token), Some(key)) => cipher
            .decrypt(token, key)
            .map(Some)
            .map_err(|_| Error::Incomplete),
        (None, None) => Ok(None),
        _ => Err(Error::Incomplete),
    }
}

#[derive(Clone, Copy, Deserialize)]
#[serde(rename_all = "snake_case")]
enum Status {
    Pending,
    Applied,
    Rejected,
}

#[derive(Deserialize)]
pub(crate) struct ResultInput {
    receipt_event_id: Uuid,
    status: Status,
    pub worker_instance_id: String,
    pub error_code: Option<String>,
    pub error_summary: Option<String>,
}

pub(crate) async fn settle(
    pool: &PgPool,
    authorization: &str,
    id: Uuid,
    body: ResultInput,
    correlation: Uuid,
) -> Result<Value, Error> {
    let (status, code, summary) = match body.status {
        Status::Pending => {
            return Err(Error::Invalid(
                "invalid_bot_application_result",
                "Result must be terminal",
            ));
        }
        Status::Applied => ("applied", None, None),
        Status::Rejected => {
            let code = body
                .error_code
                .as_deref()
                .map(strip)
                .filter(|v| !v.is_empty());
            let summary = body
                .error_summary
                .as_deref()
                .map(strip)
                .filter(|v| !v.is_empty());
            if code.is_none() || summary.is_none() {
                return Err(Error::Invalid(
                    "invalid_bot_rejection_reason",
                    "Rejected config requires a bounded error reason",
                ));
            }
            ("rejected", code, summary)
        }
    };
    let instance = strip(&body.worker_instance_id);
    if instance.is_empty() {
        return Err(Error::Invalid(
            "invalid_bot_worker_instance",
            "Worker instance is invalid",
        ));
    }
    let worker = workers::authorized(pool, authorization).await?;
    let now = Utc::now();
    let mut tx = pool.begin().await?;
    workers::lock(&mut tx, &worker, true).await?;
    let sql = format!(
        "SELECT h.id,h.service_id,{APPLICATION} FROM bot_config_applications h WHERE receipt_event_id=$1"
    );
    if let Some((application, owner, value)) = sqlx::query_as::<_, (Uuid, Uuid, Value)>(&sql)
        .bind(body.receipt_event_id)
        .fetch_optional(&mut *tx)
        .await?
    {
        if application != id {
            return Err(RECEIPT);
        }
        if owner != worker.service {
            return Err(MISSING_APPLICATION);
        }
        tx.commit().await?;
        return Ok(value);
    }
    let (version, current) = sqlx::query_as::<_, (Uuid, String)>(
        "SELECT config_version_id,status FROM bot_config_applications
        WHERE id=$1 AND service_id=$2 FOR UPDATE",
    )
    .bind(id)
    .bind(worker.service)
    .fetch_optional(&mut *tx)
    .await?
    .ok_or(MISSING_APPLICATION)?;
    if current != "pending" {
        return Err(Error::Conflict(
            "bot_config_application_already_settled",
            "Application already has a terminal result",
        ));
    }
    let sql=format!("UPDATE bot_config_applications h SET status=$2,worker_instance_id=$3,error_code=$4,error_summary=$5,
        receipt_event_id=$6,completed_at=$7,row_version=row_version+1 WHERE id=$1 AND status='pending' RETURNING {APPLICATION}");
    let result = sqlx::query_scalar::<_, Value>(&sql)
        .bind(id)
        .bind(status)
        .bind(instance)
        .bind(code)
        .bind(summary)
        .bind(body.receipt_event_id)
        .bind(now)
        .fetch_optional(&mut *tx)
        .await;
    let settled = match result {
        Err(sqlx::Error::Database(error))
            if error.constraint() == Some("uq_bot_config_application_receipt") =>
        {
            return Err(RECEIPT);
        }
        result => result?.ok_or(Error::Conflict(
            "stale_bot_config_application",
            "Application changed concurrently",
        ))?,
    };
    if status == "applied" {
        sqlx::query("UPDATE bot_services SET applied_config_version_id=$2,row_version=row_version+1,updated_at=$3
            WHERE id=$1 AND desired_config_version_id=$2").bind(worker.service).bind(version).bind(now).execute(&mut *tx).await?;
    }
    touch(&mut tx, worker.identity, now).await?;
    event(&mut tx,if status=="applied"{"bot.config.applied.v1"}else{"bot.config.rejected.v1"},"bot_config_application",id,correlation,now,
        json!({"service_id":worker.service,"config_version_id":version,"application_id":id,"status":status,"error_code":code})).await?;
    tx.commit().await?;
    Ok(settled)
}

async fn touch(
    tx: &mut Transaction<'_, Postgres>,
    identity: Uuid,
    now: chrono::DateTime<Utc>,
) -> Result<(), sqlx::Error> {
    sqlx::query("UPDATE bot_worker_identities SET last_seen_at=$2 WHERE id=$1")
        .bind(identity)
        .bind(now)
        .execute(&mut **tx)
        .await?;
    Ok(())
}
