//! Native adaptation of a trusted invitation's portable contact descriptors.
use crate::{
    client_invitation::{BootstrapContact, ClientInvitation},
    native_network::NativeNetwork,
    resources::{Resource, ResourceConfig, ResourceUse},
};
use std::{collections::BTreeSet, io};

const SAVED_INVITATION: &str = "client.invitation";
type RejoinInvitations = ([u8; 16], Option<ClientInvitation>, ClientInvitation);

pub(crate) fn import_contact(
    mut local: ResourceConfig,
    contact: &BootstrapContact,
) -> io::Result<ResourceConfig> {
    contact.validate()?;
    // An explicit replacement is a user's allow-list, including an empty one.
    // Invitations can add network facilities to defaults, never undo that list
    // or any disabled origin/use.
    if local.replacement.is_none() {
        for relay in &contact.relays {
            let role = if relay.data_relay {
                ResourceUse::DataRelay
            } else {
                ResourceUse::Signaling
            };
            if let Some(token) = &relay.auth_token {
                local.set_relay_auth_token(&relay.url, Some(token.clone()));
            }
            if let Some(resource) = local
                .defaults
                .resources
                .iter_mut()
                .find(|r| r.url == relay.url)
            {
                resource.uses.insert(role);
            } else {
                local.defaults.resources.push(Resource {
                    url: relay.url.clone(),
                    uses: BTreeSet::from([role]),
                    limitation: "trusted complete-invitation contact; not membership authority"
                        .into(),
                });
            }
        }
    }
    Ok(local)
}
pub(crate) fn save_invitation(
    node: &NativeNetwork,
    invitation: &ClientInvitation,
) -> io::Result<()> {
    crate::native_files::write_private_atomic(
        &node.directory.join(SAVED_INVITATION),
        &invitation.encode()?,
    )
}

pub(crate) fn load_invitation(node: &NativeNetwork) -> io::Result<Option<ClientInvitation>> {
    let bytes = match std::fs::read(node.directory.join(SAVED_INVITATION)) {
        Ok(bytes) => bytes,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if !bytes.starts_with(b"[") {
        return ClientInvitation::decode(&bytes).map(Some);
    }
    if let Ok((request, previous, next)) = serde_json::from_slice::<RejoinInvitations>(&bytes) {
        let invitation = if node.join.is_some_and(|binding| binding.request_id == request) {
            Some(next)
        } else {
            previous
        };
        if let Some(invitation) = &invitation {
            invitation.encode()?;
        }
        return Ok(invitation);
    }
    let [previous, next]: [ClientInvitation; 2] = serde_json::from_slice(&bytes)?;
    let binding = node.join.ok_or_else(|| io::Error::other("no saved request binding"))?;
    for invitation in [previous, next] {
        invitation.encode()?;
        if invitation.material_bytes()? == binding.invitation.encode() {
            return Ok(Some(invitation));
        }
    }
    Err(io::Error::other("saved invitations do not match the local request"))
}

/// A new code can have the same contact and network as the prior invitation.
/// The durable request ID selects the full invitation on either side of publish.
pub(crate) fn stage_rejoin_invitation(
    node: &NativeNetwork,
    next: &ClientInvitation,
    request_id: [u8; 16],
) -> io::Result<()> {
    next.encode()?;
    let bytes = serde_json::to_vec(&(request_id, load_invitation(node)?, next))?;
    crate::native_files::write_private_atomic(&node.directory.join(SAVED_INVITATION), &bytes)
}

/// Stage a replacement contact before changing the durable request binding.
/// The current binding selects its invitation on either side of an interruption.
pub(crate) fn stage_invitation(node: &NativeNetwork, next: &ClientInvitation) -> io::Result<()> {
    if let (Some(previous), Some(binding)) = (load_invitation(node)?, node.join) {
        let previous_material = previous.material_bytes()?;
        if previous_material == binding.invitation.encode()
            && previous_material != next.material_bytes()?
        {
            next.encode()?;
            let bytes = serde_json::to_vec(&[&previous, next])?;
            return crate::native_files::write_private_atomic(
                &node.directory.join(SAVED_INVITATION),
                &bytes,
            );
        }
    }
    save_invitation(node, next)
}
