//! One selector grammar for local commands and CLI selections.
use crate::local_api::LocalApiError;
use miocube_types::{
    NodeId,
    host_ipc::{LocalApiErrorCode as Code, LocalApiPeerDto},
};
use std::collections::BTreeSet;

pub fn resolve_peer(peers: &[LocalApiPeerDto], selector: &str) -> Result<NodeId, LocalApiError> {
    resolve_candidates(
        peers
            .iter()
            .map(|peer| (peer.node_id, peer.alias.as_deref())),
        selector,
    )
}

pub(crate) fn resolve_candidates<'a>(
    mut peers: impl Iterator<Item = (NodeId, Option<&'a str>)>,
    selector: &str,
) -> Result<NodeId, LocalApiError> {
    let selector = selector.trim();
    if selector.is_empty() {
        return Err(LocalApiError::new(
            Code::InvalidArgument,
            "peer must not be empty",
        ));
    }
    if let Ok(exact) = selector.to_ascii_lowercase().parse::<NodeId>() {
        return peers
            .any(|(id, _)| id == exact)
            .then_some(exact)
            .ok_or_else(|| LocalApiError::new(Code::PeerNotFound, "no peer matches the selector"));
    }
    let id_prefix = selector.to_ascii_lowercase();
    let alias_prefix = selector.to_lowercase();
    let ids: BTreeSet<_> = peers
        .filter(|(id, alias)| {
            id.to_string().starts_with(&id_prefix)
                || iroh::EndpointId::from_bytes(id.as_bytes())
                    .is_ok_and(|id| id.to_string().to_ascii_lowercase().starts_with(&id_prefix))
                || alias.is_some_and(|alias| alias.to_lowercase().starts_with(&alias_prefix))
        })
        .map(|(id, _)| id)
        .collect();
    match ids.len() {
        0 => Err(LocalApiError::new(
            Code::PeerNotFound,
            "no peer matches the selector",
        )),
        1 => Ok(*ids.first().expect("one matching peer")),
        _ => Err(LocalApiError::new(
            Code::AmbiguousPeer,
            format!(
                "ambiguous peer; candidates: {}",
                ids.iter()
                    .map(ToString::to_string)
                    .collect::<Vec<_>>()
                    .join(", ")
            ),
        )),
    }
}
