use std::path::PathBuf;

use clap::{Args, Parser, Subcommand, ValueEnum, value_parser};
use miocube_types::host_ipc::MemberRoleDto;

#[derive(Parser)]
#[command(name = "miocube", version, about = "Manage and use a MioCube node")]
pub struct Cli {
    /// Write machine-readable output (live diagnostics go to stderr).
    #[arg(long, global = true)]
    pub(crate) json: bool,
    #[command(flatten)]
    pub(crate) endpoint: Endpoint,
    #[command(subcommand)]
    pub(crate) command: Command,
}

#[derive(Args, Default)]
pub(crate) struct Endpoint {
    /// Unix LocalAPI socket.
    #[arg(long, global = true, value_name = "PATH")]
    pub socket: Option<PathBuf>,
    /// Windows LocalAPI named pipe.
    #[arg(long, global = true, value_name = "NAME")]
    pub pipe: Option<String>,
    /// Windows service to contact and authenticate, including with a pipe override.
    #[arg(long, global = true, value_name = "NAME")]
    pub service_name: Option<String>,
    /// Node profile directory.
    #[arg(long, global = true, value_name = "PATH")]
    pub data_dir: Option<PathBuf>,
}

#[derive(Subcommand)]
pub(crate) enum Command {
    /// Run the Unix node and LocalAPI listener in the foreground.
    #[cfg(unix)]
    Daemon {
        /// UID allowed to operate the daemon.
        #[arg(long)]
        operator_uid: Option<u32>,
    },
    /// Bring the node online.
    Up,
    /// Take the node offline without leaving its network.
    Down,
    /// Create a network.
    Init {
        #[arg(long)]
        alias: Option<String>,
    },
    /// Join with an invitation or pre-authorization code.
    Join {
        credential: String,
        #[arg(long)]
        precode: bool,
        #[arg(long)]
        alias: Option<String>,
    },
    /// Open or cancel pairing.
    Pair {
        #[arg(long, conflicts_with = "cancel")]
        alias: Option<String>,
        #[arg(long)]
        cancel: bool,
    },
    /// Update the node alias or local operator.
    Set(SetArgs),
    /// Create a one-time invitation, pre-authorization code, or guest pass.
    Invite(InviteArgs),
    /// List pending join requests.
    Requests,
    /// Approve a join request.
    Approve { request_id: String },
    /// Reject a join request.
    Reject { request_id: String },
    /// Leave the current network.
    Leave {
        /// Confirm leaving the network.
        #[arg(long)]
        yes: bool,
    },
    /// Request admission again after removal.
    Reapply,
    /// Show the node's current state.
    Status,
    /// List peers and their advertised services.
    Peers,
    /// Measure round-trip time to a peer.
    Ping {
        peer: String,
        #[arg(short = 'c', default_value = "4", value_parser = value_parser!(u32).range(1..=10))]
        count: u32,
    },
    /// Inspect local UDP, NAT and relay reachability.
    Netcheck,
    /// Inspect peer paths, optionally measuring throughput.
    Links {
        peer: Option<String>,
        /// Measure throughput to the selected peer.
        #[arg(long, requires = "peer")]
        throughput: bool,
    },
    /// Export redacted daemon logs.
    Logs {
        #[arg(long)]
        max_bytes: Option<usize>,
    },
    /// Open a remote terminal or execute a command.
    Ssh {
        peer: String,
        #[arg(long)]
        workspace: Option<String>,
        /// Command and arguments to run remotely after --.
        #[arg(last = true, value_name = "CMD")]
        command: Vec<String>,
    },
    /// Manage local service exposure.
    #[command(subcommand)]
    Serve(Serve),
    /// Forward a local address, or manage background forwards.
    #[command(subcommand_negates_reqs = true)]
    Forward(ForwardArgs),
    /// Transfer files and manage transfer tasks.
    #[command(subcommand)]
    File(FileCommand),
    /// View or change service access.
    #[command(subcommand)]
    Acl(Acl),
    /// Import or export an encrypted node backup.
    #[command(subcommand)]
    Backup(Backup),
    /// Export, verify, or acknowledge a network recovery card.
    #[command(subcommand)]
    RecoveryCard(RecoveryCard),
    /// Manage network roles, custody, rotation, migration and replacement.
    #[command(subcommand)]
    Admin(Admin),
}

#[derive(Args)]
#[group(required = true, multiple = true)]
pub(crate) struct SetArgs {
    #[arg(long)]
    pub alias: Option<String>,
    #[arg(long, conflicts_with = "clear_operator", value_name = "SID_OR_UID")]
    pub operator: Option<String>,
    #[arg(long)]
    pub clear_operator: bool,
}

#[derive(Args)]
pub(crate) struct InviteArgs {
    #[arg(long, group = "invite_kind", conflicts_with = "guest", requires_all = ["uses", "ttl"])]
    pub precode: bool,
    #[arg(long, group = "invite_kind", requires_all = ["service", "ttl"])]
    pub guest: bool,
    #[arg(long, requires = "precode", value_parser = value_parser!(u32).range(1..))]
    pub uses: Option<u32>,
    #[arg(long, requires = "invite_kind", value_name = "SECS", value_parser = value_parser!(u64).range(1..))]
    pub ttl: Option<u64>,
    #[arg(long, requires = "guest", value_name = "SVC")]
    pub service: Vec<String>,
    #[arg(long, requires = "guest")]
    pub alias: Option<String>,
}

#[derive(Subcommand)]
pub(crate) enum Serve {
    /// List configured targets and peer grants. See 'acl show' for protocol switches.
    List,
    Add {
        target: String,
        #[arg(long)]
        label: Option<String>,
        #[arg(long, value_name = "PEER")]
        allow: Vec<String>,
    },
    Remove {
        target: String,
    },
}

#[derive(Args)]
pub(crate) struct ForwardArgs {
    #[command(subcommand)]
    pub action: Option<ForwardAction>,
    #[arg(required = true)]
    pub peer: Option<String>,
    #[arg(required = true)]
    pub local_bind: Option<String>,
    #[arg(required = true)]
    pub remote_target: Option<String>,
    #[arg(long, value_enum)]
    pub proto: Option<Protocol>,
    #[arg(long)]
    pub bg: bool,
}

#[derive(Subcommand)]
pub(crate) enum ForwardAction {
    /// List background forwards.
    Ls,
    /// Remove a background forward.
    Rm { id: String },
}

#[derive(Clone, Copy, Default, ValueEnum)]
pub(crate) enum Protocol {
    #[default]
    Tcp,
    Udp,
}

impl Protocol {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Tcp => "tcp",
            Self::Udp => "udp",
        }
    }
}

#[derive(Subcommand)]
pub(crate) enum FileCommand {
    /// Send regular files from this computer.
    Send {
        peer: String,
        #[arg(required = true, value_name = "PATH")]
        paths: Vec<PathBuf>,
    },
    /// Save a received file without overwriting an existing file.
    Recv {
        task_id: String,
        #[arg(short = 'o', value_name = "DIR", default_value = ".")]
        directory: PathBuf,
    },
    Ls,
    Approve {
        task_id: String,
    },
    Reject {
        task_id: String,
    },
    Cancel {
        task_id: String,
    },
    Resume {
        task_id: String,
    },
}

#[derive(Subcommand)]
pub(crate) enum Acl {
    Show,
    Service {
        name: String,
        state: Switch,
    },
    Peer {
        peer: String,
        service: String,
        rule: Rule,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum Switch {
    On,
    Off,
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum Rule {
    Allow,
    Deny,
}

#[derive(Subcommand)]
pub(crate) enum Backup {
    Export {
        out_file: PathBuf,
        /// Read the passphrase from a file, or use - for redirected stdin.
        #[arg(long, value_name = "PATH")]
        passphrase_file: Option<PathBuf>,
    },
    Import {
        in_file: PathBuf,
        /// Read the passphrase from a file, or use - for redirected stdin.
        #[arg(long, value_name = "PATH")]
        passphrase_file: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub(crate) enum RecoveryCard {
    Export {
        out_file: PathBuf,
        /// Read the passphrase from a file, or use - for redirected stdin.
        #[arg(long, value_name = "PATH", conflicts_with = "paper_plaintext")]
        passphrase_file: Option<PathBuf>,
        /// Export an unencrypted card for paper transcription.
        #[arg(long, requires = "confirm_plaintext_paper")]
        paper_plaintext: bool,
        /// Confirm writing the unencrypted recovery credential.
        #[arg(long, requires = "paper_plaintext")]
        confirm_plaintext_paper: bool,
    },
    /// Confirm you saved the recovery card and unlock the node.
    Ack,
    Verify {
        in_file: PathBuf,
        /// Read the passphrase from a file, or use - for redirected stdin.
        #[arg(long, value_name = "PATH")]
        passphrase_file: Option<PathBuf>,
    },
}

#[derive(Subcommand)]
pub(crate) enum Admin {
    Role {
        peer: String,
        role: Role,
    },
    Remove {
        peer: String,
    },
    Custody,
    Rotate {
        #[arg(long)]
        trigger: bool,
    },
    Migrate,
    ReplaceExport {
        out: PathBuf,
        /// Read the passphrase from a file, or use - for redirected stdin.
        #[arg(long, value_name = "PATH")]
        passphrase_file: Option<PathBuf>,
    },
    ReplaceImport {
        r#in: PathBuf,
        /// Read the passphrase from a file, or use - for redirected stdin.
        #[arg(long, value_name = "PATH")]
        passphrase_file: Option<PathBuf>,
    },
}

#[derive(Clone, Copy, ValueEnum)]
pub(crate) enum Role {
    #[value(alias = "admin")]
    Administrator,
    Member,
}

impl From<Role> for MemberRoleDto {
    fn from(role: Role) -> Self {
        match role {
            Role::Administrator => Self::Administrator,
            Role::Member => Self::Member,
        }
    }
}
