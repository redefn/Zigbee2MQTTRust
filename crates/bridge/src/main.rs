use std::time::Duration;

use anyhow::{bail, Context};
use clap::Parser;
use znp::{mt, Client, Subsystem};

mod availability;
mod backup;
mod config;
mod control;
mod database;
mod describe;
mod form;
mod interview;
mod listen;
mod mqtt;
mod network_map;
mod permit_join;
mod scenes;
mod state;
mod web;
mod zcl_request;

/// Wait for the coordinator to report it is running after ZDO_STARTUP_FROM_APP.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Parser)]
#[command(
    name = "z2m-rs",
    version,
    about = "Zigbee bridge for Z-Stack coordinators, using Zigbee2MQTT's device database"
)]
struct Args {
    /// `tcp://slzb-06.local:6638` (mDNS name or IP) or a serial device such as /dev/ttyUSB0.
    /// Configuration file (TOML); flags override its values.
    #[arg(long, value_name = "PATH", env = "Z2M_CONFIG")]
    config: Option<std::path::PathBuf>,
    /// `tcp://host:port` or a serial device path.
    #[arg(long, env = "Z2M_COORDINATOR")]
    coordinator: Option<String>,
    /// Start the network stored in the adapter and register endpoint 1.
    /// Without it z2m-rs only reads the coordinator state and changes nothing.
    #[arg(long)]
    start: bool,
    /// Keep running and log every frame devices send to the coordinator, until Ctrl-C.
    #[arg(long)]
    listen: bool,
    /// Ask the device with this network address (e.g. 0x1a2b) for its node
    /// descriptor, endpoints and clusters. Needs a running network.
    #[arg(long, value_name = "ADDR", value_parser = describe::parse_addr)]
    describe: Option<u16>,
    /// Let new devices join for this many seconds (1-254), logging them as they
    /// join; Ctrl-C closes joining early. With --listen, joining is closed when
    /// listening stops. Needs a running network.
    #[arg(long, value_name = "SECONDS", value_parser = clap::value_parser!(u8).range(1..=254))]
    permit_join: Option<u8>,
    /// Device for --set and --get: IEEE address (0x and 16 hex digits) or network address.
    #[arg(long, value_name = "ADDR")]
    device: Option<String>,
    /// Interviews a device from the database again and shows what differs from
    /// its record; changes nothing.
    #[arg(long, value_name = "ADDR")]
    interview: Option<String>,
    /// Send a Zigbee2MQTT `/set` message to --device, e.g. '{"state_l1":"ON","brightness_l1":128}'.
    #[arg(long, value_name = "JSON", requires = "device")]
    set: Option<String>,
    /// Send a Zigbee2MQTT `/get` message to --device, e.g. '{"brightness_l2":""}'.
    #[arg(long, value_name = "JSON", requires = "device")]
    get: Option<String>,
    /// Zigbee2MQTT's `database.db`. Lists the known devices at startup; `--listen`
    /// saves announced network address changes to it. Use a copy while z2m-rs is
    /// in development, never the file of a Zigbee2MQTT that still runs.
    #[arg(long, value_name = "PATH", env = "Z2M_DATABASE")]
    database: Option<std::path::PathBuf>,
    /// Write a coordinator backup (Zigbee2MQTT's `coordinator_backup.json` format)
    /// to this file. Only reads from the adapter. The file holds the network key.
    #[arg(long, value_name = "PATH")]
    backup: Option<std::path::PathBuf>,
    /// Erase the adapter and form a new network. Everything the adapter knew,
    /// paired devices included, is lost. An adapter that already has a network
    /// needs --backup as well, which saves it first.
    #[arg(long, conflicts_with = "restore")]
    form_network: bool,
    /// Erase the adapter and restore this backup (`coordinator_backup.json` from
    /// z2m-rs or Zigbee2MQTT) onto it, then start the network. Frame counters
    /// are raised by 2500. An adapter that already has a network needs --backup
    /// to another file as well, which saves it first.
    #[arg(long, value_name = "PATH")]
    restore: Option<std::path::PathBuf>,
    /// Channel for --form-network (11-26); 11 by default, like Zigbee2MQTT.
    #[arg(long, value_name = "CHANNEL", requires = "form_network",
          value_parser = clap::value_parser!(u8).range(11..=26))]
    channel: Option<u8>,
    /// PAN ID for --form-network, e.g. 0x1a62; random by default.
    #[arg(long, value_name = "ID", requires = "form_network", value_parser = form::parse_pan_id)]
    pan_id: Option<u16>,
    /// Where `--listen` keeps device state; `state.json` next to the database by default.
    #[arg(long, value_name = "PATH", env = "Z2M_STATE")]
    state: Option<std::path::PathBuf>,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        // No colour codes in `docker logs` and journald.
        .with_ansi(std::io::IsTerminal::is_terminal(&std::io::stdout()))
        .init();
    let args = Args::parse();
    let config = match &args.config {
        Some(path) => config::Config::load(path)?,
        None => config::Config::default(),
    };
    let coordinator = args
        .coordinator
        .clone()
        .or_else(|| config.coordinator.clone())
        .context(
            "no coordinator: pass --coordinator or set `coordinator` in the configuration file",
        )?;
    let database = args.database.clone().or_else(|| config.database.clone());
    if (args.device.is_some() || args.interview.is_some()) && database.is_none() {
        bail!("--device and --interview need a database: pass --database or set `database` in the configuration file");
    }
    tracing::info!(version = env!("CARGO_PKG_VERSION"), %coordinator, "z2m-rs starting");

    let db = database
        .as_ref()
        .map(|path| {
            database::Database::load(path).with_context(|| format!("loading {}", path.display()))
        })
        .transpose()?;
    if let Some(db) = &db {
        log_devices(db, &config);
    }

    let io = znp::transport::connect(&coordinator)
        .await
        .with_context(|| format!("connecting to {coordinator}"))?;
    let (client, io_task) = Client::spawn(io);

    let capabilities = mt::ping(&client).await.context(
        "coordinator did not answer SYS_PING; is another host (e.g. Zigbee2MQTT) connected?",
    )?;
    let version = mt::version(&client).await?;
    tracing::info!(
        capabilities = format!("0x{capabilities:04x}"),
        product = version.product,
        firmware = format!("{}.{}.{}", version.major, version.minor, version.maint),
        revision = ?version.revision,
        "Z-Stack coordinator found"
    );

    let configured = mt::has_configured(&client).await?;
    let mut device = mt::device_info(&client).await?;
    tracing::info!(ieee = %device.ieee, state = device.device_state, configured, "adapter state");

    // Read before anything is written: --backup may not overwrite it.
    let restore_from = args.restore.as_deref().map(backup::load).transpose()?;
    let erases = args.form_network || restore_from.is_some();
    if erases && configured && args.backup.is_none() {
        bail!(
            "the adapter already has a network; --form-network and --restore erase it, \
             add --backup PATH to save it first"
        );
    }
    if let (Some(from), Some(to)) = (&args.restore, &args.backup) {
        if std::fs::canonicalize(from).ok() == std::fs::canonicalize(to).ok() {
            bail!("--backup must name another file than --restore");
        }
    }
    // A network about to be erased need not be started.
    if args.start && !erases && device.device_state != mt::DEV_ZB_COORD {
        if !configured {
            bail!("the adapter has no commissioned network; add --form-network to form one");
        }
        start_network(&client).await?;
        device = mt::device_info(&client).await?;
    }

    let mut current = None;
    if let Some(path) = &args.backup {
        if !configured {
            bail!("the adapter has no commissioned network to back up");
        }
        current = Some(backup::run(&client, path, db.as_ref()).await?);
    }

    if let Some(target) = &restore_from {
        if let Some(current) = &current {
            if current.extended_pan_id == target.extended_pan_id
                && current.pan_id == target.pan_id
                && current.network_key == target.network_key
            {
                bail!("the adapter already holds this network; nothing to restore (use --start)");
            }
        }
        form::restore(&client, target).await?;
        device = mt::device_info(&client).await?;
    }

    if args.form_network {
        let options = form::options(device.ieee, args.channel, args.pan_id)?;
        form::run(&client, &options).await?;
        if let Some(db) = &db {
            let old = db
                .devices()
                .filter(|d| d.device_type != database::DeviceType::Coordinator)
                .count();
            if old > 0 {
                tracing::warn!(
                    devices = old,
                    "the database lists devices of the old network; they cannot talk to the new one"
                );
            }
        }
        device = mt::device_info(&client).await?;
    }

    let running = device.device_state == mt::DEV_ZB_COORD;
    if running {
        let nwk = mt::network_info(&client).await?;
        tracing::info!(
            pan_id = format!("0x{:04x}", nwk.pan_id),
            ext_pan_id = %nwk.ext_pan_id,
            channel = nwk.channel,
            "network is running"
        );
        if args.start {
            // Z-Stack keeps endpoint registrations in RAM; a duplicate is reported as a status error.
            match mt::af_register(&client, 1, mt::PROFILE_HA, 0x0005).await {
                Ok(()) => tracing::info!("registered endpoint 1"),
                Err(znp::Error::Status { status, .. }) => {
                    tracing::info!(
                        status,
                        "endpoint 1 not registered, probably already present"
                    )
                }
                Err(err) => return Err(err.into()),
            }
        }
    } else {
        tracing::warn!(
            state = device.device_state,
            "coordinator is not running a network; run with --start to resume it"
        );
    }

    if args.describe.is_some() && !running {
        bail!("--describe needs a running network; add --start");
    }
    if let Some(addr) = args.describe {
        describe::describe(&client, addr).await?;
    }

    if (args.set.is_some() || args.get.is_some()) && !running {
        bail!("--set and --get need a running network; add --start");
    }
    if let (Some(device), Some(db)) = (&args.device, &db) {
        let zcl = zcl_request::ZclClient::new(client.clone());
        if let Some(message) = &args.get {
            control::get(&zcl, db, device, message).await?;
        }
        if let Some(message) = &args.set {
            control::set(&zcl, db, device, message).await?;
        }
    }

    if let (Some(text), Some(db)) = (&args.interview, &db) {
        if !running {
            bail!("--interview needs a running network; add --start");
        }
        interview::compare(&client, db, device.ieee, text).await?;
    }

    if args.permit_join.is_some() && !running {
        bail!("--permit-join needs a running network; add --start");
    }
    if args.listen {
        if !running {
            bail!("--listen needs a running network; add --start");
        }
        // Closes joining when its time is up while listening goes on.
        let mut closer = None;
        if let Some(seconds) = args.permit_join {
            permit_join::open(&client, seconds).await?;
            let client = client.clone();
            closer = Some(tokio::spawn(async move {
                tokio::time::sleep(Duration::from_secs(seconds.into())).await;
                permit_join::close(&client).await
            }));
        }
        let state_path = args
            .state
            .clone()
            .or_else(|| config.state_path())
            .or_else(|| database.as_ref().map(|db| db.with_file_name("state.json")));
        let scenes =
            scenes::SceneStore::load(state_path.as_ref().map(|p| p.with_file_name("scenes.json")))?;
        let store = state::StateStore::load(state_path)?;
        let listened = listen::listen(&client, db, device.ieee, store, scenes, &config).await;
        if let Some(closer) = closer {
            if closer.is_finished() {
                closer.await??;
            } else {
                closer.abort();
                permit_join::close(&client).await?;
            }
        }
        listened?;
    } else if let Some(seconds) = args.permit_join {
        permit_join::run(&client, seconds).await?;
    }

    drop(client);
    io_task.await??;
    Ok(())
}

fn log_devices(db: &database::Database, config: &config::Config) {
    let devices: Vec<_> = db
        .devices()
        .filter(|d| d.device_type != database::DeviceType::Coordinator)
        .collect();
    tracing::info!(path = %db.path().display(), devices = devices.len(), "database loaded");
    for device in devices {
        tracing::info!(
            ieee = %device.ieee_addr,
            name = config.device_name(device.ieee_addr).unwrap_or("-"),
            nwk_addr = format!("0x{:04x}", device.nwk_addr),
            kind = ?device.device_type,
            model = device.model_id.as_deref().unwrap_or("?"),
            manufacturer = device.manuf_name.as_deref().unwrap_or("?"),
            interviewed = device.interview_completed,
            "known device"
        );
    }
}

async fn start_network(client: &Client) -> anyhow::Result<()> {
    tracing::info!("starting the network stored in the adapter");
    let mut events = client.subscribe();
    let status = mt::startup_from_app(client, 100).await?;
    tracing::debug!(status, "ZDO_STARTUP_FROM_APP accepted");
    znp::client::wait_for(&mut events, STARTUP_TIMEOUT, |f| {
        f.subsystem == Subsystem::Zdo
            && f.command == mt::zdo::STATE_CHANGE_IND
            && f.data.first() == Some(&mt::DEV_ZB_COORD)
    })
    .await
    .context("coordinator did not reach the running state")?;
    Ok(())
}
