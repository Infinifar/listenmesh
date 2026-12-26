//! Share a room identifier without transferring endpoints or credentials.

use super::RoomError;
use std::fmt::Write as _;

fn prefix(service: &str, library: &str) -> Result<String, RoomError> {
    for alias in [service, library] {
        if !(1..=64).contains(&alias.len())
            || matches!(alias, "." | "..")
            || !alias
                .bytes()
                .all(|b| b.is_ascii_alphanumeric() || b"_-.".contains(&b))
        {
            return Err(RoomError::Invalid {
                reason: "invalid service or library alias".into(),
            });
        }
    }
    Ok(format!("listenmesh://join/v1/{service}/{library}/"))
}

/// Create a shareable link with the room name and two public aliases.
/// Both listeners configure the service and library locally.
///
/// # Errors
/// Rejects invalid aliases and room IDs.
#[uniffi::export]
pub fn room_invite_link(
    room: String,
    service: String,
    library: String,
) -> Result<String, RoomError> {
    let mut link = prefix(&service, &library)?;
    if !(1..=512).contains(&room.len()) {
        return Err(RoomError::Invalid {
            reason: "expected 1 to 512 UTF-8 bytes for the room".into(),
        });
    }
    for byte in room.bytes() {
        let _ = write!(link, "{byte:02x}");
    }
    Ok(link)
}

/// Return the room name only when the link matches the locally selected
/// room service and music library. The application retains control of both URLs.
///
/// # Errors
/// Rejects other services, libraries and noncanonical links.
#[uniffi::export]
pub fn room_from_invite(
    link: String,
    service: String,
    library: String,
) -> Result<String, RoomError> {
    let invalid = || RoomError::Invalid {
        reason: "invalid invitation for this service and library".into(),
    };
    let hex = link
        .strip_prefix(&prefix(&service, &library)?)
        .ok_or_else(invalid)?;
    if !(2..=1024).contains(&hex.len())
        || hex.len() % 2 != 0
        || !hex
            .bytes()
            .all(|b| b.is_ascii_digit() || (b'a'..=b'f').contains(&b))
    {
        return Err(invalid());
    }
    let bytes = (0..hex.len())
        .step_by(2)
        .map(|i| u8::from_str_radix(&hex[i..i + 2], 16).map_err(|_| invalid()))
        .collect::<Result<Vec<_>, _>>()?;
    String::from_utf8(bytes).map_err(|_| invalid())
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn links_round_trip_opaque_names_and_reject_wrong_local_configuration() -> Result<(), RoomError>
    {
        for room in ["β/房间?#".to_owned(), "é".repeat(256)] {
            let link = room_invite_link(room.clone(), "east".into(), "home".into())?;
            assert_eq!(
                room_from_invite(link.clone(), "east".into(), "home".into())?,
                room
            );
            assert!(room_from_invite(link.clone(), "west".into(), "home".into()).is_err());
            assert!(room_from_invite(link, "east".into(), "other".into()).is_err());
        }
        Ok(())
    }

    #[test]
    fn malformed_links_and_embedded_urls_are_refused() {
        for tail in [
            "", "0", "ff", "CEB2", "6162?k=x", "61#x", "%61", "61/62", "💿",
        ] {
            let link = format!("listenmesh://join/v1/s/l/{tail}");
            assert!(room_from_invite(link, "s".into(), "l".into()).is_err());
        }
        for alias in ["", ".", "..", "wss://music", "a/b", "a@b", "a:b", "a?b"] {
            assert!(room_invite_link("r".into(), alias.into(), "home".into()).is_err());
        }
        assert!(room_invite_link("é".repeat(257), "s".into(), "l".into()).is_err());
    }
}
