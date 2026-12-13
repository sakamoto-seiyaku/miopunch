# MioCube glossary

**MioCube** is the product name, after Mio’s two wooden cube hair ties in *Nichijou*. Package names, commands and protocol identifiers use `miocube`. Use the [module specifications](docs/specs/README.md) for product rules and the [decision records](docs/adr/README.md) for their rationale.

## Identity and authority

- **Network identity** identifies a private network, independently of the devices administering it.
- **Node identity** identifies a logical node, independently of its address, path, network or display name.
- **Genesis credential** is the root authority material for a particular network.
- **Genesis recovery card** is a portable confidential backup of that credential, distinct from a node backup or a copy of management history.
- **Genesis elevation** authorizes a particular privileged operation.
- **Management recovery** restores authority in the original network.
- **Node role** is guest, ordinary member or administrator. Credential custody is separate.
- **Daily administrator** manages ordinary membership and service access.
- **Administrator revocation** removes the daily administrator role, not membership.
- **Membership and authorization** distinguish belonging to a network from permission to perform an operation.
- **Local authorization state** is the effective view derived from the verified records available to a node.
- **Local network state** includes membership, authority and contact information.
- **Control-state history** includes the signed records and their verification dependencies.
- **Synchronization completion** refers to records verified and saved for the sources and scope of one exchange.

## Joining, leaving and moving

- **Invitation trust** identifies the intended network and contact through personally trusted delivery.
- **Precode** is a preauthorized invitation.
- **Designated redemption node** is the sole node responsible for a precode’s redemption ledger.
- **Network admission secret** gates restricted bootstrap access; it is neither a node identity nor a membership grant.
- **Admission-secret delivery** supplies the network admission secret to an approved node.
- **Admission-secret rotation** replaces the shared network admission secret.
- **Admission success** is the joining node’s durable receipt of its verified authorization and admission secret.
- **Pending admission completion** means approval exists but required material is still outstanding.
- **Admission completion via a new precode** uses a fresh code rather than transferring the original ledger.
- **Manual-admission rejection** ends a particular request.
- **Guest node** has temporary service access through a scoped invitation.
- **Membership lifetime** is distinct from the period in which an invitation can be redeemed.
- **Disconnection** interrupts participation without ending membership.
- **Leaving a network** is the node’s voluntary end to its membership.
- **Member removal** revokes membership.
- **Rejoining** establishes fresh membership authorization after leaving or removal.
- **Network migration** (私网迁移) moves a node from one MioCube private network to another; the destination grants its own membership.
- **Access-network change** (接入网络变化) is a change in how a node reaches peers, such as switching from Wi-Fi to cellular. Its private-network membership does not change.
- **Migration preparation** validates the destination network while the source is active.
- **Single active network** describes where the node runs ordinary services.
- **Node migration** moves the same logical node to replacement hardware; adding another concurrent device creates another node.
- **Node backup** (`NodeBackup`) is the portable backup of an existing node used for same-identity replacement.
- **Encrypted envelope** is the passphrase-protected, purpose-bound format used for a node backup or genesis recovery card.

## Connections and services

- **Contact/discovery** finds peers or exchanges connection messages.
- **Private signaling** protects connection messages for the intended endpoints.
- **Control bootstrap** establishes restricted protected communication before normal business is available.
- **Default resource configuration** supplies the initial contact, observation and connection resources.
- **Node maintenance policy** sets a node’s background contact and path-exploration effort.
- **Address scope** classifies an endpoint address as physical private LAN, public internet or virtual tunnel/shared overlay, independently of transport protocol.
- **Data path** carries the end-to-end session.
- **Primary-path coordination** aligns both members of a shared QUIC session on the same active data path while allowing either side to veto a directionally degraded path.
- **Data relay** forwards application traffic.
- **Member data relay** forwards opaque datagrams through an admitted native member.
- **Shared member QUIC session** is the admitted connection on which two members open service streams.
- **Per-stream load balancing** assigns concurrent business streams to eligible direct paths.
- **Business channel** is the authorized application’s ongoing read/write context, distinct from the transport streams that currently carry it. Acknowledging bytes on the channel does not confirm that a recipient has saved a file.
- **Channel takeover position** (通道接管位置) marks how far the receiving business channel has accepted responsibility for delivering a continuous sequence of bytes, even if its current transport stream ends. The application may not have read those bytes yet.
- **Application service** is a user-facing capability between nodes.
- **Virtual networking** connects member devices and approved remote subnets through a layer-3 unicast overlay.
- **L1 VIP** is a deterministic virtual IP address assigned to a member node within the network-wide pool.
- **L3 subnet route** is a logical route to a provider's LAN subnet, separate from its access rules and individual provider offers.
- **4via6** represents a site's IPv4 destination inside the network's ULA prefix to distinguish overlapping subnets.
- **Route offer** is a particular provider's advertisement of a subnet route, subject to approval and local acceptance.
- **Service capability declaration** advertises what a node can provide.
- **Service-access policy** grants or limits actual access.
- **Clipboard relay** advertises the source’s current entry for retrieval by authorized participants.
- **Notification sync** mirrors newly posted notifications from an authorized member device to a subscribed device in real time.
- **Notification lifetime** starts when the source observes a new notification and ends on retirement. Reuse of the same OS key starts a different lifetime.
- **Notification display lease** bounds how long a viewer may keep a mirrored notification visible without fresh confirmation from its source.
- **Notification action** is a one-use permission to dismiss or reply to a particular revision of a source notification. Hiding a local copy is a separate viewer choice.
- **Paste lease** preserves a receiver’s committed clipboard file selection across transient path switches or reconnects until completion, cancellation or access revocation.
- **File task** tracks a transfer to a particular recipient.
- **Desktop stream session** is a live view, system-audio and input-control attachment to one of a peer’s desktop displays, distinct from a recoverable business channel and from edge-crossing desktop input.
- **Host display mode** determines whether a desktop stream session leaves the host display’s physical resolution unchanged or temporarily matches the viewer’s display resolution with automatic restoration.
- **Encode resolution cap** limits the video stream’s encoded dimensions without altering the host’s physical display mode.
- **Remote shell session** is the remote workspace, distinct from its current terminal attachment.
- **Product ping** is a request to the peer’s ping service.
- **Link information** is the local view of members, sessions and their paths.
- **Browser client** is an independent network participant.
- **Browser role parity** means platform limitations do not add a separate class of membership or authority.

## Local host and operations

- **Host service** (后台节点服务) is a machine-level background service that owns a device’s node identity, network connectivity and authorization independently of any graphical window or user login session.
- **LocalAPI** is the typed local command, response and event interface to the running node, distinct from the member protocol.
- **HostControl** is the NSH contract for calling the node host regardless of its process layout.
- **Read-only caller** (`ReadOnly`) has limited local query and diagnostic access.
- **Operator** (操作员, `Operator`) has delegated local authority for daily operations, not network administrator authority.
- **Local administrator** (`Admin`) can manage local host privileges and invoke restricted host operations; network and genesis authority are checked separately.
