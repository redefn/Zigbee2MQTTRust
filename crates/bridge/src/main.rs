use std::time::Duration;

use anyhow::{bail, Context};
use clap::Parser;
use znp::af::{Address, IncomingMsg};
use znp::{mt, Client, FrameType, Subsystem};

/// Wait for the coordinator to report it is running after ZDO_STARTUP_FROM_APP.
const STARTUP_TIMEOUT: Duration = Duration::from_secs(60);

#[derive(Parser)]
#[command(
    version,
    about = "Zigbee2MQTT-compatible bridge for Z-Stack coordinators"
)]
struct Args {
    /// `tcp://<slzb-06-ip>:6638` or a serial device such as /dev/ttyUSB0.
    #[arg(long, env = "Z2M_COORDINATOR")]
    coordinator: String,
    /// Start the network stored in the adapter and register endpoint 1.
    /// Without it z2m-rs only reads the coordinator state and changes nothing.
    #[arg(long)]
    start: bool,
    /// Keep running and log every frame devices send to the coordinator, until Ctrl-C.
    #[arg(long)]
    listen: bool,
}

#[tokio::main(flavor = "current_thread")]
async fn main() -> anyhow::Result<()> {
    tracing_subscriber::fmt()
        .with_env_filter(
            tracing_subscriber::EnvFilter::try_from_default_env().unwrap_or_else(|_| "info".into()),
        )
        .init();
    let args = Args::parse();
    tracing::info!(version = env!("CARGO_PKG_VERSION"), coordinator = %args.coordinator, "z2m-rs starting");

    let io = znp::transport::connect(&args.coordinator)
        .await
        .with_context(|| format!("connecting to {}", args.coordinator))?;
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

    if args.start && device.device_state != mt::DEV_ZB_COORD {
        if !configured {
            bail!(
                "the adapter has no commissioned network; form one with Zigbee2MQTT first \
                 (z2m-rs cannot commission a network yet)"
            );
        }
        start_network(&client).await?;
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

    if args.listen {
        if !running {
            bail!("--listen needs a running network; add --start");
        }
        listen(&client).await?;
    }

    drop(client);
    io_task.await??;
    Ok(())
}

/// Logs incoming application frames until Ctrl-C or until the connection drops.
async fn listen(client: &Client) -> anyhow::Result<()> {
    use tokio::sync::broadcast::error::RecvError;
    tracing::info!("listening for device frames, Ctrl-C to stop");
    let mut events = client.subscribe();
    let ctrl_c = tokio::signal::ctrl_c();
    tokio::pin!(ctrl_c);
    loop {
        let frame = tokio::select! {
            result = &mut ctrl_c => {
                result?;
                tracing::info!("stopping");
                return Ok(());
            }
            frame = events.recv() => match frame {
                Ok(frame) => frame,
                Err(RecvError::Lagged(missed)) => {
                    tracing::warn!(missed, "frames dropped, the log could not keep up");
                    continue;
                }
                Err(RecvError::Closed) => bail!("connection to the coordinator closed"),
            },
        };
        match IncomingMsg::parse(&frame) {
            Some(Ok(msg)) => {
                let src = match msg.src {
                    Address::Short(addr) => format!("0x{addr:04x}"),
                    Address::Ieee(ieee) => ieee.to_string(),
                };
                tracing::info!(
                    src,
                    endpoint = msg.src_endpoint,
                    cluster = format!("0x{:04x}", msg.cluster),
                    lqi = msg.link_quality,
                    data = hex(&msg.data),
                    "frame from device"
                );
            }
            Some(Err(err)) => tracing::warn!(%err, "unparseable AF frame"),
            None if frame.frame_type == FrameType::Areq => tracing::debug!(
                subsystem = ?frame.subsystem,
                command = format!("0x{:02x}", frame.command),
                data = hex(&frame.data),
                "coordinator event"
            ),
            None => {}
        }
    }
}

fn hex(bytes: &[u8]) -> String {
    bytes.iter().map(|b| format!("{b:02x}")).collect()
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
