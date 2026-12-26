use serde_json::{json, Value};

use crate::db::{CallLogRecord, ContactRecord, MessageRecord};

pub fn contact_payload(
    device_id: &str,
    display_name: &str,
    phone_numbers: &[String],
    emails: &[String],
    organization: &str,
    photo_uri: &str,
    raw_data: &str,
) -> Value {
    json!({
        "deviceId": device_id,
        "displayName": display_name,
        "phoneNumbers": phone_numbers,
        "emails": emails,
        "organization": organization,
        "photoUri": photo_uri,
        "rawData": raw_data,
    })
}

pub fn contact_payload_from_record(c: &ContactRecord) -> Value {
    let phones: Vec<String> = serde_json::from_str(&c.phone_numbers).unwrap_or_default();
    let emails: Vec<String> = serde_json::from_str(&c.emails).unwrap_or_default();
    contact_payload(
        &c.contact_id,
        &c.display_name,
        &phones,
        &emails,
        &c.organization,
        &c.photo_uri,
        &c.raw_data,
    )
}

#[allow(clippy::too_many_arguments)]
pub fn message_payload(
    device_id: &str,
    thread_id: &str,
    address: &str,
    contact_name: &str,
    body: &str,
    date: &str,
    date_sent: &str,
    msg_type: i32,
    read: i32,
) -> Value {
    json!({
        "deviceId": device_id,
        "threadId": thread_id,
        "address": address,
        "contactName": contact_name,
        "body": body,
        "date": date,
        "dateSent": date_sent,
        "type": msg_type,
        "read": read,
    })
}

pub fn message_payload_from_record(m: &MessageRecord) -> Value {
    message_payload(
        &m.message_id,
        &m.thread_id,
        &m.address,
        &m.contact_name,
        &m.body,
        &m.date,
        &m.date_sent,
        m.msg_type,
        m.read,
    )
}

pub fn call_log_payload(
    device_id: &str,
    number: &str,
    contact_name: &str,
    call_type: i32,
    date: &str,
    duration: i64,
) -> Value {
    json!({
        "deviceId": device_id,
        "number": number,
        "contactName": contact_name,
        "type": call_type,
        "date": date,
        "duration": duration,
    })
}

pub fn call_log_payload_from_record(l: &CallLogRecord) -> Value {
    call_log_payload(
        &l.call_id,
        &l.number,
        &l.contact_name,
        l.call_type,
        &l.date,
        l.duration,
    )
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn payload_builders_roundtrip_db_records() {
        let payload = contact_payload(
            "1",
            "Alice",
            &["+86 138-0000-0000".into()],
            &[],
            "Org",
            "",
            "{}",
        );
        assert_eq!(
            payload["phoneNumbers"],
            serde_json::json!(["+86 138-0000-0000"])
        );
        assert_eq!(payload["displayName"], "Alice");
    }
}
