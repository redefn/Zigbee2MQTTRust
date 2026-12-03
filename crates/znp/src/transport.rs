//! Opens the byte stream to the coordinator: TCP for the SLZB-06 over
//! Ethernet, or a serial port for USB adapters.

use tokio::io::{AsyncRead, AsyncWrite};
use tokio::net::TcpStream;

use crate::Error;

pub trait Io: AsyncRead + AsyncWrite + Unpin + Send {}

impl<T: AsyncRead + AsyncWrite + Unpin + Send> Io for T {}

/// Z-Stack's default UART speed.
pub const SERIAL_BAUD: u32 = 115_200;

/// `tcp://slzb-06.local:6638` (host name or IP) or a serial device such as `/dev/ttyUSB0`.
pub async fn connect(address: &str) -> Result<Box<dyn Io>, Error> {
    if let Some(host) = address.strip_prefix("tcp://") {
        let stream = TcpStream::connect(host).await?;
        stream.set_nodelay(true)?;
        return Ok(Box::new(stream));
    }
    if address.starts_with('/') || address.starts_with("COM") {
        return open_serial(address);
    }
    Err(Error::Address(address.to_owned()))
}

#[cfg(feature = "serial")]
fn open_serial(path: &str) -> Result<Box<dyn Io>, Error> {
    use tokio_serial::SerialPortBuilderExt;
    let port = tokio_serial::new(path, SERIAL_BAUD)
        .open_native_async()
        .map_err(std::io::Error::from)?;
    Ok(Box::new(port))
}

#[cfg(not(feature = "serial"))]
fn open_serial(path: &str) -> Result<Box<dyn Io>, Error> {
    Err(Error::Address(format!(
        "{path} (built without the `serial` feature)"
    )))
}
