//! Select a room on a native QUIC listener shared by several rooms.

use lmp_core::message::{Extension, RoomId};

/// Capability and extension for selecting the room by its opaque ID.
pub const ROOM_ROUTE_EXTENSION: &str = "x.lmp.room-route";
/// Application close code for a room assigned to a different node.
pub const WRONG_NODE_CLOSE_CODE: u32 = 14;
/// Application close code when a node cannot open the requested room.
pub const ROOM_UNAVAILABLE_CLOSE_CODE: u32 = 15;
/// Maximum UTF-8 byte length of a routed room ID.
pub const MAX_ROUTED_ROOM_BYTES: usize = 512;

/// Encodes a room route when the requested ID fits the binding limit.
#[must_use]
pub fn encode_room_route(room: &RoomId) -> Option<Extension> {
    (1..=MAX_ROUTED_ROOM_BYTES)
        .contains(&room.0.len())
        .then(|| Extension {
            name: ROOM_ROUTE_EXTENSION.into(),
            payload: room.0.as_bytes().to_vec(),
        })
}

/// Decodes an opaque UTF-8 room ID from a complete routing extension.
#[must_use]
pub fn decode_room_route(extension: Extension) -> Option<RoomId> {
    if extension.name != ROOM_ROUTE_EXTENSION
        || !(1..=MAX_ROUTED_ROOM_BYTES).contains(&extension.payload.len())
    {
        return None;
    }
    String::from_utf8(extension.payload).ok().map(RoomId)
}

#[cfg(test)]
mod tests {
    use super::*;
    use lmp_core::codec::encode;
    use lmp_core::message::{ClientMessage, Envelope};
    use lmp_core::time::{Epoch, Rev};
    use std::fmt::Write as _;

    #[test]
    fn room_route_matches_the_transport_vector() -> Result<(), Box<dyn std::error::Error>> {
        let room = RoomId("β/room".into());
        let route = encode_room_route(&room).ok_or("route rejected")?;
        let mut wire = String::new();
        for byte in encode(&Envelope::new(
            Epoch(3),
            Rev(5),
            ClientMessage::Extension(route.clone()),
        ))? {
            write!(wire, "{byte:02x}")?;
        }
        assert_eq!(
            wire,
            include_str!("../tests/golden/room-route-v0.1.hex").trim()
        );
        assert_eq!(decode_room_route(route), Some(room));
        Ok(())
    }

    #[test]
    fn rejects_empty_oversized_and_invalid_utf8_routes() {
        assert!(encode_room_route(&RoomId(String::new())).is_none());
        assert!(encode_room_route(&RoomId("β".repeat(257))).is_none());
        for payload in [vec![], vec![b'a'; 513], vec![0xff]] {
            assert!(
                decode_room_route(Extension {
                    name: ROOM_ROUTE_EXTENSION.into(),
                    payload
                })
                .is_none()
            );
        }
    }
}
