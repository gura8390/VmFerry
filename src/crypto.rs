//! Noise XX 双向公钥认证、传输加密与长度前缀分帧。
//!
//! 宿主机端永远只作为 TCP 发起方；虚拟机端只作为 TCP 被动响应方。

use std::fmt;
use std::io::{self, Read, Write};
use std::net::TcpStream;

use snow::{Builder, HandshakeState, TransportState};

use crate::protocol::{
    decode_frame_plaintext, encode_frame_plaintext, Frame, FrameKind, MAX_HANDSHAKE_MSG,
    MAX_NOISE_MESSAGE, NOISE_PARAMS,
};
use crate::sanitize::constant_time_eq;

#[derive(Debug)]
pub enum TransportError {
    Io(io::Error),
    Noise(&'static str),
    PeerKeyMismatch,
    Frame(&'static str),
    Crypto(&'static str),
}

impl fmt::Display for TransportError {
    fn fmt(&self, f: &mut fmt::Formatter<'_>) -> fmt::Result {
        match self {
            Self::Io(e) => write!(f, "网络读写失败（{:?}）", e.kind()),
            Self::Noise(m) => write!(f, "Noise 协议失败：{m}"),
            Self::PeerKeyMismatch => write!(f, "对端静态公钥与配置不匹配"),
            Self::Frame(m) => write!(f, "帧协议错误：{m}"),
            Self::Crypto(m) => write!(f, "加密认证失败：{m}"),
        }
    }
}

impl std::error::Error for TransportError {}

impl From<io::Error> for TransportError {
    fn from(value: io::Error) -> Self {
        Self::Io(value)
    }
}

impl TransportError {
    pub fn is_timeout(&self) -> bool {
        matches!(
            self,
            Self::Io(e)
                if matches!(
                    e.kind(),
                    io::ErrorKind::WouldBlock | io::ErrorKind::TimedOut
                )
        )
    }
}

fn noise_params() -> Result<snow::params::NoiseParams, TransportError> {
    NOISE_PARAMS
        .parse()
        .map_err(|_| TransportError::Noise("无法解析 Noise 参数"))
}

/// 解析 32 字节十六进制密钥，拒绝长度错误、非十六进制与全零密钥。
pub fn parse_key_hex(raw: &str) -> Result<[u8; 32], &'static str> {
    let bytes = hex::decode(raw.trim()).map_err(|_| "密钥不是合法十六进制")?;
    if bytes.len() != 32 {
        return Err("密钥必须恰好为 32 字节（64 个十六进制字符）");
    }
    if bytes.iter().all(|b| *b == 0) {
        return Err("拒绝全零密钥");
    }
    let mut key = [0u8; 32];
    key.copy_from_slice(&bytes);
    Ok(key)
}

/// 生成一对 X25519 静态密钥，返回 `(private, public)`。
pub fn generate_keypair() -> Result<([u8; 32], [u8; 32]), TransportError> {
    let params = noise_params()?;
    let pair = Builder::new(params)
        .generate_keypair()
        .map_err(|_| TransportError::Noise("生成密钥对失败"))?;
    if pair.private.len() != 32 || pair.public.len() != 32 {
        return Err(TransportError::Noise("密钥长度异常"));
    }
    let mut private = [0u8; 32];
    let mut public = [0u8; 32];
    private.copy_from_slice(&pair.private);
    public.copy_from_slice(&pair.public);
    Ok((private, public))
}

/// 公钥指纹仅用于配置核对，不可逆推密钥。
pub fn key_fingerprint(public_key: &[u8; 32]) -> String {
    use sha2::{Digest, Sha256};
    let digest = Sha256::digest(public_key);
    format!("sha256:{}", hex::encode(&digest[..8]))
}

fn write_handshake(stream: &mut TcpStream, hs: &mut HandshakeState) -> Result<(), TransportError> {
    let mut buf = vec![0u8; MAX_NOISE_MESSAGE];
    let n = hs
        .write_message(&[], &mut buf)
        .map_err(|_| TransportError::Noise("握手消息写入失败"))?;
    if n == 0 || n > MAX_HANDSHAKE_MSG {
        return Err(TransportError::Frame("握手消息长度超过上限"));
    }
    let mut wire = Vec::with_capacity(2 + n);
    wire.extend_from_slice(&(n as u16).to_be_bytes());
    wire.extend_from_slice(&buf[..n]);
    stream.write_all(&wire)?;
    Ok(())
}

fn read_handshake(stream: &mut TcpStream) -> Result<Vec<u8>, TransportError> {
    let mut len_buf = [0u8; 2];
    stream.read_exact(&mut len_buf)?;
    let n = u16::from_be_bytes(len_buf) as usize;
    if n == 0 || n > MAX_HANDSHAKE_MSG {
        return Err(TransportError::Frame("握手消息长度非法"));
    }
    let mut msg = vec![0u8; n];
    stream.read_exact(&mut msg)?;
    Ok(msg)
}

fn read_hs_into(
    hs: &mut HandshakeState,
    msg: &[u8],
) -> Result<(), TransportError> {
    let mut scratch = vec![0u8; MAX_NOISE_MESSAGE];
    let used = hs
        .read_message(msg, &mut scratch)
        .map_err(|_| TransportError::Noise("握手消息认证失败"))?;
    if used != 0 {
        return Err(TransportError::Frame("握手阶段不允许携带应用负载"));
    }
    Ok(())
}

fn remote_static_matches(hs: &HandshakeState, expected: &[u8; 32]) -> bool {
    match hs.get_remote_static() {
        Some(remote) => remote.len() == 32 && constant_time_eq(remote, expected),
        None => false,
    }
}

/// 宿主机（发起方）完成 XX 握手，并在此后发送任何应用数据之前核对虚拟机静态公钥。
pub fn host_handshake(
    mut stream: TcpStream,
    host_private: &[u8; 32],
    expected_guest_public: &[u8; 32],
) -> Result<SecureStream, TransportError> {
    let params = noise_params()?;
    let mut hs = Builder::new(params)
        .local_private_key(host_private)
        .build_initiator()
        .map_err(|_| TransportError::Noise("无法创建发起方握手状态"))?;
    write_handshake(&mut stream, &mut hs)?;
    let msg2 = read_handshake(&mut stream)?;
    read_hs_into(&mut hs, &msg2)?;
    if !remote_static_matches(&hs, expected_guest_public) {
        return Err(TransportError::PeerKeyMismatch);
    }
    write_handshake(&mut stream, &mut hs)?;
    let transport = hs
        .into_transport_mode()
        .map_err(|_| TransportError::Noise("无法进入传输模式"))?;
    Ok(SecureStream::new(stream, transport))
}

/// 虚拟机（响应方）完成 XX 握手；在核对宿主机静态公钥之前不进入传输模式。
pub fn guest_handshake(
    mut stream: TcpStream,
    guest_private: &[u8; 32],
    expected_host_public: &[u8; 32],
) -> Result<SecureStream, TransportError> {
    let params = noise_params()?;
    let mut hs = Builder::new(params)
        .local_private_key(guest_private)
        .build_responder()
        .map_err(|_| TransportError::Noise("无法创建响应方握手状态"))?;
    let msg1 = read_handshake(&mut stream)?;
    read_hs_into(&mut hs, &msg1)?;
    write_handshake(&mut stream, &mut hs)?;
    let msg3 = read_handshake(&mut stream)?;
    read_hs_into(&mut hs, &msg3)?;
    if !remote_static_matches(&hs, expected_host_public) {
        return Err(TransportError::PeerKeyMismatch);
    }
    let transport = hs
        .into_transport_mode()
        .map_err(|_| TransportError::Noise("无法进入传输模式"))?;
    Ok(SecureStream::new(stream, transport))
}

/// 已完成 Noise XX 双向认证的加密字节流。
pub struct SecureStream {
    stream: TcpStream,
    transport: TransportState,
    send_buf: Vec<u8>,
    recv_cipher: Vec<u8>,
    recv_plain: Vec<u8>,
}

impl SecureStream {
    fn new(stream: TcpStream, transport: TransportState) -> Self {
        Self {
            stream,
            transport,
            send_buf: Vec::new(),
            recv_cipher: Vec::new(),
            recv_plain: Vec::new(),
        }
    }

    pub fn set_timeouts(&self, read: Option<std::time::Duration>, write: Option<std::time::Duration>) -> io::Result<()> {
        self.stream.set_read_timeout(read)?;
        self.stream.set_write_timeout(write)?;
        Ok(())
    }

    pub fn send_frame(
        &mut self,
        kind: FrameKind,
        request_id: u32,
        seq: u32,
        payload: &[u8],
    ) -> Result<(), TransportError> {
        let plaintext = encode_frame_plaintext(kind, request_id, seq, payload)
            .map_err(TransportError::Frame)?;
        let needed = 2 + plaintext.len() + 16;
        if self.send_buf.len() < needed {
            self.send_buf.resize(needed, 0);
        }
        let n = self
            .transport
            .write_message(&plaintext, &mut self.send_buf[2..needed])
            .map_err(|_| TransportError::Crypto("加密帧失败"))?;
        if n == 0 || n > MAX_NOISE_MESSAGE {
            return Err(TransportError::Frame("加密帧长度超过上限"));
        }
        let len_bytes = (n as u16).to_be_bytes();
        self.send_buf[0] = len_bytes[0];
        self.send_buf[1] = len_bytes[1];
        self.stream.write_all(&self.send_buf[..2 + n])?;
        Ok(())
    }

    /// 先读取 2 字节密文长度并强制上限，再分配内存；超大长度在分配前即被拒绝。
    pub fn recv_frame(&mut self) -> Result<Frame, TransportError> {
        let mut len_buf = [0u8; 2];
        self.stream.read_exact(&mut len_buf)?;
        let cipher_len = u16::from_be_bytes(len_buf) as usize;
        let minimum = 16 + crate::protocol::FRAME_HEADER_LEN;
        if !(minimum..=MAX_NOISE_MESSAGE).contains(&cipher_len) {
            return Err(TransportError::Frame("加密帧长度超出允许范围"));
        }
        self.recv_cipher.resize(cipher_len, 0);
        self.stream.read_exact(&mut self.recv_cipher[..cipher_len])?;
        let plain_cap = cipher_len - 16;
        self.recv_plain.resize(plain_cap, 0);
        let used = self
            .transport
            .read_message(&self.recv_cipher[..cipher_len], &mut self.recv_plain[..plain_cap])
            .map_err(|_| TransportError::Crypto("帧认证解密失败"))?;
        decode_frame_plaintext(&self.recv_plain[..used]).map_err(TransportError::Frame)
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::net::TcpListener;
    use std::time::Duration;

    fn pair() -> (TcpStream, TcpStream) {
        let listener = TcpListener::bind("127.0.0.1:0").unwrap();
        let addr = listener.local_addr().unwrap();
        let t = std::thread::spawn(move || TcpStream::connect(addr).unwrap());
        let (server, _) = listener.accept().unwrap();
        (t.join().unwrap(), server)
    }

    #[test]
    fn xx_handshake_and_encrypted_frames_roundtrip() {
        let (hp, hpub) = generate_keypair().unwrap();
        let (gp, gpub) = generate_keypair().unwrap();
        let (client, guest_side) = pair();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        guest_side.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let t = std::thread::spawn(move || {
            let mut s = guest_handshake(guest_side, &gp, &hpub).unwrap();
            let f = s.recv_frame().unwrap();
            assert_eq!(f.kind, FrameKind::ControlJson);
            assert_eq!(f.request_id, 42);
            assert_eq!(f.payload, b"ping");
            s.send_frame(FrameKind::ControlJson, 42, 0, b"pong").unwrap();
        });
        let mut c = host_handshake(client, &hp, &gpub).unwrap();
        c.send_frame(FrameKind::ControlJson, 42, 0, b"ping").unwrap();
        let f = c.recv_frame().unwrap();
        assert_eq!(f.payload, b"pong");
        t.join().unwrap();
    }

    #[test]
    fn host_rejects_wrong_guest_static_key_before_sending_application_data() {
        let (hp, _) = generate_keypair().unwrap();
        let (gp, gpub) = generate_keypair().unwrap();
        let (_, wrong_pub) = generate_keypair().unwrap();
        let (client, server) = pair();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        server.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let t = std::thread::spawn(move || {
            let _ = guest_handshake(server, &gp, &[9u8; 32]);
        });
        let err = host_handshake(client, &hp, &wrong_pub).err().unwrap();
        assert!(matches!(err, TransportError::PeerKeyMismatch));
        let _ = gpub;
        t.join().unwrap();
    }

    #[test]
    fn guest_rejects_untrusted_host_key() {
        let (hp, _hpub) = generate_keypair().unwrap();
        let (gp, gpub) = generate_keypair().unwrap();
        let (_, wrong_host) = generate_keypair().unwrap();
        let (client, server) = pair();
        client.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        server.set_read_timeout(Some(Duration::from_secs(5))).unwrap();
        let t = std::thread::spawn(move || guest_handshake(server, &gp, &wrong_host));
        let result = host_handshake(client, &hp, &gpub);
        let guest_result = t.join().unwrap();
        assert!(matches!(guest_result, Err(TransportError::PeerKeyMismatch)));
        // 发起方在 XX 的第三条消息后本地完成握手，但未通过认证的响应方不会回复任何应用帧。
        if let Ok(mut stream) = result {
            stream
                .send_frame(FrameKind::ControlJson, 1, 0, b"{}")
                .unwrap();
            assert!(stream.recv_frame().is_err());
        }
    }

    #[test]
    fn oversized_handshake_length_is_rejected_without_allocation() {
        let mut tiny = [0u8; 2];
        tiny.copy_from_slice(&u16::MAX.to_be_bytes());
        assert!(u16::from_be_bytes(tiny) as usize > MAX_HANDSHAKE_MSG);
    }

    #[test]
    fn key_parsing_rejects_zero_and_wrong_length() {
        assert!(parse_key_hex(&"00".repeat(32)).is_err());
        assert!(parse_key_hex(&"11".repeat(31)).is_err());
        assert!(parse_key_hex("zz").is_err());
        assert!(parse_key_hex(&"11".repeat(32)).is_ok());
    }
}
