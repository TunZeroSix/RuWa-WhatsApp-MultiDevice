//! WhatsApp addresses. People can be reached by phone number or by a private "LID"; storage and
//! the API always use the phone number when it is known.

use crate::error::{ApiError, Result};
use whatsapp_rust::prelude::*;

/// Reads a phone number, group ID or full address the way API callers write them.
pub fn parse(raw: &str) -> Result<Jid> {
    let raw = raw.trim().trim_start_matches('+');
    if raw.is_empty() {
        return Err(ApiError::invalid("phone number cannot be empty"));
    }
    if raw.contains('@') {
        return match raw.parse::<Jid>() {
            Ok(jid) if !jid.user.is_empty() => Ok(jid),
            _ => Err(ApiError::jid(format!("invalid JID {raw}"))),
        };
    }
    let digits: String = raw.chars().filter(|c| !" -()".contains(*c)).collect();
    if digits.starts_with('0') {
        return Err(ApiError::invalid(
            "phone number must be in international format (should not start with 0). For Indonesian numbers, use 62xxx format instead of 08xxx",
        ));
    }
    // Old group IDs contain a dash and were stripped above, so they need their full address.
    if digits.is_empty() || !digits.chars().all(|c| c.is_ascii_digit()) {
        return Err(ApiError::jid(format!("invalid phone number {raw}")));
    }
    Ok(if digits.len() <= 15 { Jid::pn(digits) } else { Jid::group(digits) })
}

pub fn parse_as(raw: &str, server: Server, what: &str) -> Result<Jid> {
    let jid = if raw.contains('@') { parse(raw)? } else { Jid::new(raw.trim(), server) };
    if jid.server != server || jid.user.is_empty() {
        return Err(ApiError::jid(format!("{raw} is not a {what} ID")));
    }
    Ok(jid)
}

pub fn group(raw: &str) -> Result<Jid> {
    parse_as(raw, Server::Group, "group")
}

pub fn newsletter(raw: &str) -> Result<Jid> {
    parse_as(raw, Server::Newsletter, "newsletter")
}

pub fn is_status(jid: &Jid) -> bool {
    jid.server == Server::Broadcast && jid.user == "status"
}

pub fn is_person(jid: &Jid) -> bool {
    jid.is_pn() || jid.is_lid()
}

/// Drops the device part and replaces a LID by its phone number when WhatsApp told us.
pub async fn canonical(client: &Client, jid: &Jid) -> Jid {
    let plain = jid.to_non_ad();
    if plain.is_lid()
        && let Ok(Some(entry)) = client.get_lid_pn_entry(&plain).await
    {
        return Jid::pn(&*entry.phone_number);
    }
    plain
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn reads_numbers_groups_and_addresses() {
        for (raw, want) in [
            ("+62 812-3456", "628123456@s.whatsapp.net"),
            ("628123456@s.whatsapp.net", "628123456@s.whatsapp.net"),
            ("120363012345678901", "120363012345678901@g.us"),
            ("123@lid", "123@lid"),
            ("status@broadcast", "status@broadcast"),
        ] {
            assert_eq!(parse(raw).unwrap().to_string(), want);
        }
        for bad in ["", "+", "0812345", "hello", "@s.whatsapp.net", "1@nowhere.test"] {
            assert!(parse(bad).is_err(), "{bad:?}");
        }
        assert!(group("628@s.whatsapp.net").is_err() && newsletter("12@newsletter").is_ok());
    }
}
