//! CLI entry points for operating sharded QUIC and WSS listeners.

use std::collections::HashMap;
use std::error::Error;
use std::io::{self, Write as _};
use std::net::SocketAddr;
use std::path::{Path, PathBuf};

use lmp_core::message::RoomId;
use lmp_quic::MAX_ROUTED_ROOM_BYTES;
use lmp_server::quic::{
    NodeConfig, serve_node, serve_node_with_room_tokens, serve_node_with_wss, web::NodeListener,
};
use lmp_server::room::RoomConfig;
use lmp_server::sharding::{ShardNode, Topology, rebalance};

use super::{
    AppResult, ServerMode, export_certificate, export_metrics, load_identity, read_join_token,
    read_token_file, server_options, server_shutdown, value,
};

pub(crate) fn routed_room(name: String) -> AppResult<RoomId> {
    if !(1..=MAX_ROUTED_ROOM_BYTES).contains(&name.len()) {
        return Err(format!("room ID must have 1–{MAX_ROUTED_ROOM_BYTES} UTF-8 bytes").into());
    }
    Ok(RoomId(name))
}

pub(crate) async fn read_topology(path: &Path) -> AppResult<Topology> {
    let text = tokio::fs::read_to_string(path).await?;
    Ok(Topology::parse(&text)?)
}

pub(crate) async fn route_command(mut args: impl Iterator<Item = String>) -> AppResult {
    let routing = PathBuf::from(value(&mut args, "routing file")?);
    let room = routed_room(value(&mut args, "room")?)?;
    if args.next().is_some() {
        return Err("unexpected route argument".into());
    }
    let topology = read_topology(&routing).await?;
    let (node, address) = topology.owner(&room);
    writeln!(io::stdout().lock(), "{node} {address}")?;
    Ok(())
}

pub(crate) async fn rebalance_command(mut args: impl Iterator<Item = String>) -> AppResult {
    let catalog = PathBuf::from(value(&mut args, "catalog directory")?);
    let layout = PathBuf::from(value(&mut args, "nodes file")?);
    if args.next().is_some() {
        return Err("unexpected rebalance argument".into());
    }
    let topology = read_topology(&layout).await?;
    let report = tokio::task::spawn_blocking(move || rebalance(&catalog, &topology)).await??;
    writeln!(
        io::stdout().lock(),
        "rooms={} moved={}",
        report.rooms,
        report.moved
    )?;
    Ok(())
}

pub(crate) async fn node_command(mut args: impl Iterator<Item = String>) -> AppResult {
    let address: SocketAddr = value(&mut args, "bind socket address")?.parse()?;
    let catalog = PathBuf::from(value(&mut args, "catalog directory")?);
    let id = value(&mut args, "node ID")?;
    let name = id.clone();
    let tls_name = value(&mut args, "TLS name")?;
    let certificate = PathBuf::from(value(&mut args, "certificate path")?);
    let options = server_options(ServerMode::Node, args)?;
    let shutdown = server_shutdown()?;
    let join_token = read_join_token(options.join_token_file.as_deref()).await?;
    let mut tokens = HashMap::new();
    for (room, path) in options.room_token_files {
        let token = read_token_file(&path, "--room-token-file").await?;
        if tokens.values().any(|other| token.matches(other)) {
            return Err("each --room-token-file must contain a distinct token".into());
        }
        tokens.insert(room, token);
    }
    let (wss, wss_status) = if let Some(wss) = options.wss {
        let (chain, key) =
            tokio::task::spawn_blocking(move || super::browser::read_tls(wss.certificate, wss.key))
                .await??;
        let listener = NodeListener::bind(&wss.addresses, &wss.origin, chain, key).await?;
        let addresses = listener
            .local_addrs()?
            .iter()
            .map(ToString::to_string)
            .collect::<Vec<_>>();
        (Some(listener), format!(" wss={}", addresses.join(",")))
    } else {
        (None, String::new())
    };
    let (node, identity) = tokio::task::spawn_blocking(move || {
        let node = ShardNode::open(&catalog, &id)?;
        let identity = load_identity(tls_name, Some(node.identity()))?;
        Ok::<_, Box<dyn Error + Send + Sync>>((node, identity))
    })
    .await?
    .map_err(|error| -> Box<dyn Error> { error })?;
    let (endpoint, buffer_status) = if let Some(count) = options.udp_recv_sockets {
        let (endpoint, effective) = lmp_quic::server_endpoint_with_udp_recv_sockets(
            address,
            identity.certificate.clone(),
            identity.key.into(),
            count,
            options.udp_recv_buffer,
        )?;
        (
            endpoint,
            format!(" udp_recv_buffer_bytes={effective} udp_recv_sockets={count}"),
        )
    } else if let Some(requested) = options.udp_recv_buffer {
        let (endpoint, effective) = lmp_quic::server_endpoint_with_udp_recv_buffer(
            address,
            identity.certificate.clone(),
            identity.key.into(),
            requested,
        )?;
        (endpoint, format!(" udp_recv_buffer_bytes={effective}"))
    } else {
        let endpoint =
            lmp_quic::server_endpoint(address, identity.certificate.clone(), identity.key.into())?;
        (endpoint, String::new())
    };
    if let Some(addr) = options.metrics_addr {
        export_metrics(addr)?;
    }
    export_certificate(&certificate, identity.certificate.as_ref(), true).await?;
    writeln!(
        io::stdout().lock(),
        "listening={} node={name} certificate={}{buffer_status}{wss_status}",
        endpoint.local_addr()?,
        certificate.display()
    )?;
    let mut config = NodeConfig {
        write_behind: options.policy,
        room: RoomConfig {
            join_token,
            ..RoomConfig::default()
        },
        ..NodeConfig::default()
    };
    if let Some(max_rooms) = options.max_rooms {
        config.max_rooms = max_rooms;
    }
    if !tokens.is_empty() {
        serve_node_with_room_tokens(endpoint, node, config, wss, tokens, shutdown).await?;
    } else if let Some(listener) = wss {
        serve_node_with_wss(endpoint, node, config, listener, shutdown).await?;
    } else {
        serve_node(endpoint, node, config, shutdown).await?;
    }
    Ok(())
}
