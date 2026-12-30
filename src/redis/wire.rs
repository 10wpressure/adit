//! One request at a time. The codec bounds declared lengths before allocation.
//! A single receive buffer also bounds aggregate traffic across commands.
use super::{Error, Result};
use resp_proto::{ParseError, ParseOptions, Value};
use tokio::{
    io::{AsyncReadExt as _, AsyncWriteExt as _},
    net::TcpStream,
};

const BUDGET: usize = 64 * 1024;
const PREVIEW: usize = 4096;

pub(super) struct Connection {
    socket: TcpStream,
    buffer: Vec<u8>,
}

impl From<std::io::Error> for Error {
    fn from(_: std::io::Error) -> Self {
        Self::Connection
    }
}

impl Connection {
    pub async fn open(auth: &adit::config::Resolved, db: u32) -> Result<Self> {
        let address = auth
            .url
            .expose()
            .strip_prefix("redis://")
            .filter(|s| !s.contains(['/', '@', '?', '#']) && !s.contains(char::is_whitespace))
            .ok_or(Error::Config)?;
        if auth.user.expose().is_empty() || auth.password.expose().is_empty() {
            return Err(Error::Config);
        }
        let socket = TcpStream::connect(address).await?;
        socket.set_nodelay(true)?;
        let mut conn = Self {
            socket,
            buffer: vec![0; BUDGET],
        };
        conn.ok(&[
            b"AUTH",
            auth.user.expose().as_bytes(),
            auth.password.expose().as_bytes(),
        ])
        .await?;
        conn.ok(&[b"SELECT", db.to_string().as_bytes()]).await?;
        Ok(conn)
    }

    async fn call(&mut self, args: &[&[u8]]) -> Result<Value> {
        let (depth, max_bulk) = match args[0] {
            b"SCAN" | b"HSCAN" => (2, self.buffer.len()),
            b"GETRANGE" => (0, PREVIEW),
            b"AUTH" | b"SELECT" | b"TYPE" | b"PTTL" | b"STRLEN" | b"HLEN" | b"HSTRLEN"
            | b"LLEN" | b"SCARD" | b"ZCARD" | b"XLEN" => (0, 0),
            _ => return Err(Error::Refused),
        };
        let command = Value::array(args.iter().map(|a| Value::bulk_string(a)).collect());
        let mut bytes = vec![0; command.encoded_len()];
        command.encode(&mut bytes);
        self.socket.write_all(&bytes).await?;

        let options = ParseOptions::new()
            .max_bulk_string_len(max_bulk.min(self.buffer.len()))
            .max_depth(depth)
            .max_total_items(self.buffer.len() / size_of::<Value>())
            .max_line_len(512);
        let mut used = 0;
        loop {
            if used == self.buffer.len() {
                return Err(Error::Limit);
            }
            let n = self.socket.read(&mut self.buffer[used..]).await?;
            if n == 0 {
                return Err(Error::Connection);
            }
            used += n;
            let value = match Value::parse_with_options(&self.buffer[..used], &options) {
                Ok((value, size)) if size == used => value,
                Err(ParseError::Incomplete) => continue,
                Err(ParseError::CollectionTooLarge(_) | ParseError::BulkStringTooLong { .. }) => {
                    return Err(Error::Limit);
                }
                // resp-proto 0.0.2 reports these limits as generic protocol errors.
                Err(ParseError::Protocol(msg))
                    if matches!(msg.as_str(), "bulk string too large" | "line too long") =>
                {
                    return Err(Error::Limit);
                }
                _ => return Err(Error::Protocol),
            };
            self.buffer.truncate(self.buffer.len() - used);
            return match value {
                Value::Error(_) if args[0] == b"AUTH" => Err(Error::Auth),
                Value::Error(message) if message.starts_with(b"WRONGTYPE ") => Err(Error::Changed),
                Value::Error(message) if message.as_ref() == b"ERR syntax error" => {
                    Err(Error::Syntax)
                }
                Value::Error(_) => Err(Error::Refused),
                other => Ok(other),
            };
        }
    }

    async fn ok(&mut self, args: &[&[u8]]) -> Result<()> {
        match self.call(args).await? {
            Value::SimpleString(s) if s.as_ref() == b"OK" => Ok(()),
            _ => Err(Error::Protocol),
        }
    }

    pub async fn kind(&mut self, key: &[u8]) -> Result<String> {
        match self.call(&[b"TYPE", key]).await? {
            Value::SimpleString(s)
                if !s.is_empty()
                    && s.iter()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) =>
            {
                String::from_utf8(s.to_vec()).map_err(|_| Error::Protocol)
            }
            _ => Err(Error::Protocol),
        }
    }

    pub async fn integer(&mut self, args: &[&[u8]]) -> Result<i64> {
        self.call(args).await?.as_integer().ok_or(Error::Protocol)
    }

    pub async fn range(&mut self, key: &[u8], offset: u64) -> Result<Vec<u8>> {
        let end = offset + PREVIEW as u64 - 1;
        match self
            .call(&[
                b"GETRANGE",
                key,
                offset.to_string().as_bytes(),
                end.to_string().as_bytes(),
            ])
            .await?
        {
            Value::BulkString(s) => Ok(s.to_vec()),
            _ => Err(Error::Protocol),
        }
    }

    pub async fn page(&mut self, args: &[&[u8]]) -> Result<(String, Vec<Vec<u8>>)> {
        let page = self.call(args).await?;
        let [Value::BulkString(cursor), Value::Array(items)] =
            page.as_array().ok_or(Error::Protocol)?
        else {
            return Err(Error::Protocol);
        };
        let cursor = std::str::from_utf8(cursor)
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or(Error::Protocol)?;
        let mut names = Vec::with_capacity(items.len());
        for item in items {
            let Value::BulkString(name) = item else {
                return Err(Error::Protocol);
            };
            names.push(name.to_vec());
        }
        names.sort_unstable();
        names.dedup();
        Ok((cursor.to_string(), names))
    }
}
