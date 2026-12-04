pub mod dto;
mod files;
pub mod guard;
pub mod hub;
pub mod owner_post;
pub mod post_fixture;
pub mod probe;
pub mod server;
pub mod ui_tabs;

use std::{
    io,
    net::{IpAddr, Ipv4Addr, SocketAddr},
};

pub fn validate_listen(address: SocketAddr) -> Result<(), String> {
    if address.ip() != IpAddr::V4(Ipv4Addr::LOCALHOST) {
        return Err("listen address must be 127.0.0.1".into());
    }
    Ok(())
}

pub async fn bind(address: SocketAddr) -> Result<tokio::net::TcpListener, (i32, String)> {
    validate_listen(address).map_err(|e| (2, e))?;
    tokio::net::TcpListener::bind(address).await.map_err(|e| {
        if e.kind() == io::ErrorKind::AddrInUse {
            (3, format!("{address} is already in use"))
        } else {
            (2, format!("cannot listen on {address}: {e}"))
        }
    })
}
