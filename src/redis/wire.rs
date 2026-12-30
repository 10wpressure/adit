//! redis-rs owns command encoding and response decoding. Its parser has no
//! byte budget, so bound the single RESP2 reply before handing it over.
use super::{Error, Result};
use ::redis::{Cmd, Value, parse_redis_value};
use tokio::{
    io::{AsyncBufReadExt as _, AsyncReadExt as _, AsyncWriteExt as _, BufReader},
    net::TcpStream,
};

const BUDGET: usize = 64 * 1024;
const PREVIEW: usize = 4096;

pub(super) struct Connection {
    socket: BufReader<TcpStream>,
    left: usize,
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
            socket: BufReader::new(socket),
            left: BUDGET,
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
        let max_bulk = match args[0] {
            b"SCAN" | b"HSCAN" => BUDGET,
            b"GETRANGE" => PREVIEW,
            b"AUTH" | b"SELECT" | b"TYPE" | b"PTTL" | b"STRLEN" | b"HLEN" | b"HSTRLEN"
            | b"LLEN" | b"SCARD" | b"ZCARD" | b"XLEN" => 0,
            _ => return Err(Error::Refused),
        };
        let request = Cmd::new().arg(args).get_packed_command();
        self.socket.write_all(&request).await?;
        let frame = self.receive(max_bulk).await?;
        match parse_redis_value(&frame).map_err(|_| Error::Protocol)? {
            Value::ServerError(_) if args[0] == b"AUTH" => Err(Error::Auth),
            Value::ServerError(e) if e.code() == "WRONGTYPE" => Err(Error::Changed),
            Value::ServerError(e) if e.code() == "ERR" && e.details() == Some("syntax error") => {
                Err(Error::Syntax)
            }
            Value::ServerError(_) => Err(Error::Refused),
            value => Ok(value),
        }
    }

    // Only SCAN and HSCAN can return arrays: [cursor, [name, ...]].
    async fn receive(&mut self, max_bulk: usize) -> Result<Vec<u8>> {
        let mut frame = Vec::new();
        let mut parts = 1;
        let mut index = 0;
        while index < parts {
            let start = frame.len();
            let available = self
                .left
                .checked_sub(start)
                .filter(|&n| n > 0)
                .ok_or(Error::Limit)?;
            let n = (&mut self.socket)
                .take(available.min(512) as u64)
                .read_until(b'\n', &mut frame)
                .await?;
            if n == 0 {
                return Err(Error::Connection);
            }
            let line = frame[start..]
                .strip_suffix(b"\r\n")
                .ok_or(Error::Protocol)?;
            let Some((&prefix, body)) = line.split_first() else {
                return Err(Error::Protocol);
            };
            let size = || {
                std::str::from_utf8(body)
                    .ok()
                    .and_then(|s| s.parse::<usize>().ok())
                    .ok_or(Error::Protocol)
            };
            match prefix {
                b'*' if max_bulk == BUDGET && index == 0 && body == b"2" => parts = 3,
                b'*' if index == 2 => {
                    let count = size()?;
                    if count > self.left / size_of::<Value>() {
                        return Err(Error::Limit);
                    }
                    parts += count;
                }
                b'$' => {
                    let len = size()?;
                    if len > max_bulk || frame.len() + len + 2 > self.left {
                        return Err(Error::Limit);
                    }
                    let offset = frame.len();
                    frame.resize(offset + len + 2, 0);
                    self.socket.read_exact(&mut frame[offset..]).await?;
                }
                b'+' | b'-' | b':' if index == 0 => {}
                _ => return Err(Error::Protocol),
            }
            index += 1;
        }
        self.left -= frame.len();
        Ok(frame)
    }

    async fn ok(&mut self, args: &[&[u8]]) -> Result<()> {
        match self.call(args).await? {
            Value::Okay => Ok(()),
            _ => Err(Error::Protocol),
        }
    }

    pub async fn kind(&mut self, key: &[u8]) -> Result<String> {
        match self.call(&[b"TYPE", key]).await? {
            Value::SimpleString(s)
                if !s.is_empty()
                    && s.bytes()
                        .all(|b| b.is_ascii_alphanumeric() || matches!(b, b'_' | b'-')) =>
            {
                Ok(s)
            }
            _ => Err(Error::Protocol),
        }
    }

    pub async fn integer(&mut self, args: &[&[u8]]) -> Result<i64> {
        match self.call(args).await? {
            Value::Int(n) => Ok(n),
            _ => Err(Error::Protocol),
        }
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
            Value::BulkString(s) => Ok(s),
            _ => Err(Error::Protocol),
        }
    }

    pub async fn page(&mut self, args: &[&[u8]]) -> Result<(String, Vec<Vec<u8>>)> {
        let Value::Array(page) = self.call(args).await? else {
            return Err(Error::Protocol);
        };
        let Ok([Value::BulkString(cursor), Value::Array(items)]) = <[Value; 2]>::try_from(page)
        else {
            return Err(Error::Protocol);
        };
        let cursor = std::str::from_utf8(&cursor)
            .ok()
            .and_then(|s| s.parse::<u64>().ok())
            .ok_or(Error::Protocol)?;
        let mut names = Vec::with_capacity(items.len());
        for item in items {
            let Value::BulkString(name) = item else {
                return Err(Error::Protocol);
            };
            names.push(name);
        }
        names.sort_unstable();
        names.dedup();
        Ok((cursor.to_string(), names))
    }
}
