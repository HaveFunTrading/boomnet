//! Websocket backed by a user supplied [`DataSource`] instead of a network stream.
//!
//! Useful for tests, simulations or replaying captured traffic through the same frame handling
//! code that consumes a live connection. The data source produces already decoded frames, so there
//! is no handshake, framing or network IO involved. A websocket created this way can only receive
//! frames.
//!
//! ## Examples
//!
//! ```
//! use boomnet::ws::ds::DataSource;
//! use boomnet::ws::{Error, Websocket, WebsocketFrame};
//!
//! struct Fixed;
//!
//! impl DataSource for Fixed {
//!     fn next(&self) -> Result<Option<WebsocketFrame<'_>>, Error> {
//!         Ok(Some(WebsocketFrame::Text(true, b"hello")))
//!     }
//! }
//!
//! let mut ws = Websocket::from_data_source(Fixed).unwrap();
//! assert_eq!(ws.receive_next().unwrap(), Some(WebsocketFrame::Text(true, b"hello")));
//! ```

use crate::ws::{Error, State, Websocket, WebsocketFrame};
use std::io;

pub trait DataSource {
    fn next(&self) -> Result<Option<WebsocketFrame<'_>>, Error>;

    fn into_stream(self) -> DataSourceStream<Self>
    where
        Self: Sized,
    {
        DataSourceStream { data_source: self }
    }
}

pub struct DataSourceStream<D> {
    data_source: D,
}

impl<D: DataSource> Websocket<DataSourceStream<D>> {
    pub fn receive_next(&mut self) -> Result<Option<WebsocketFrame<'_>>, Error> {
        self.stream.data_source.next()
    }
}

impl<D: DataSource> Websocket<D> {
    pub fn from_data_source(data_source: D) -> io::Result<Websocket<DataSourceStream<D>>> {
        Ok(Websocket {
            stream: data_source.into_stream(),
            closed: false,
            state: State::connection(Default::default()),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn should_use_custom_data_source() {
        struct CustomDataSource;

        impl DataSource for CustomDataSource {
            fn next(&self) -> Result<Option<WebsocketFrame<'_>>, Error> {
                Ok(Some(WebsocketFrame::Text(true, b"foo")))
            }
        }

        let mut ws = Websocket::from_data_source(CustomDataSource).unwrap();

        if let Some(WebsocketFrame::Text(_fin, data)) = ws.receive_next().unwrap() {
            assert_eq!(b"foo", data)
        } else {
            panic!("test failed")
        }
    }
}
