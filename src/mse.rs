//! Message Stream Encryption, also called protocol encryption (MSE/PE): the obfuscation most
//! BitTorrent clients understand.
//!
//! A 768-bit Diffie-Hellman exchange gives a shared secret, which with the info-hash keys an RC4
//! stream in each direction. **This is obfuscation, not security**: it hides the protocol from
//! simple traffic classification and lets us talk to peers that insist on it. It does not
//! authenticate anyone, RC4 is weak, addresses stay visible, and trackers and the DHT are
//! untouched.
//!
//! ```text
//! A -> B  Ya, padding
//! B -> A  Yb, padding
//! A -> B  H(req1,S), H(req2,SKEY) ^ H(req3,S), E(VC, crypto_provide, len(padC), padC, len(IA)), E(IA)
//! B -> A  E(VC, crypto_select, len(padD), padD), then the chosen stream
//! ```

use sha1::{Digest, Sha1};
use std::collections::hash_map::RandomState;
use std::hash::{BuildHasher, Hasher};
use std::io;
use std::pin::Pin;
use std::task::{ready, Context, Poll};
use tokio::io::{AsyncRead, AsyncReadExt, AsyncWrite, AsyncWriteExt, ReadBuf};

/// When to encrypt peer connections.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub enum Encryption {
    /// Plaintext only; encrypted connections are refused.
    Off,
    /// Accept both. Dial plaintext, and try encrypted if the peer will not talk that way.
    #[default]
    Allow,
    /// Accept both. Dial encrypted first, and fall back to plaintext.
    Prefer,
    /// Encrypted only, in both directions.
    Require,
}

impl Encryption {
    /// What to try when dialing, in order (`true` = encrypted).
    pub fn attempts(self) -> &'static [bool] {
        match self {
            Encryption::Off => &[false],
            Encryption::Allow => &[false, true],
            Encryption::Prefer => &[true, false],
            Encryption::Require => &[true],
        }
    }
}

const PLAINTEXT: u32 = 1;
const RC4: u32 = 2;
/// Bytes of a public key or the shared secret.
const KEY_LEN: usize = 96;
/// The longest padding the protocol allows.
const MAX_PAD: usize = 512;
/// How every plaintext connection starts.
pub const PLAIN_PREFIX: &[u8; 20] = b"\x13BitTorrent protocol";

fn bad(what: &'static str) -> io::Error {
    io::Error::new(io::ErrorKind::InvalidData, what)
}

fn hash(parts: &[&[u8]]) -> [u8; 20] {
    let mut h = Sha1::new();
    parts.iter().for_each(|p| h.update(p));
    h.finalize().into()
}

/// Unpredictable enough for padding and obfuscation keys: hashes whose keys the standard library
/// seeds from the operating system, mixed with the clock. Not a general-purpose generator.
fn random(out: &mut [u8]) {
    for chunk in out.chunks_mut(20) {
        let mut seed = [0u8; 40];
        for (i, word) in seed.chunks_mut(8).enumerate() {
            let mut h = RandomState::new().build_hasher();
            h.write_usize(i);
            if let Ok(t) = std::time::SystemTime::now().duration_since(std::time::UNIX_EPOCH) {
                h.write_u128(t.as_nanos());
            }
            word.copy_from_slice(&h.finish().to_le_bytes());
        }
        chunk.copy_from_slice(&hash(&[&seed])[..chunk.len()]);
    }
}

fn padding() -> Vec<u8> {
    let mut n = [0u8; 2];
    random(&mut n);
    let mut pad = vec![0; usize::from(u16::from_le_bytes(n)) % (MAX_PAD + 1)];
    random(&mut pad);
    pad
}

// ---------------------------------------------------------------- RC4

#[derive(Clone)]
struct Rc4 {
    s: [u8; 256],
    i: u8,
    j: u8,
}

impl Rc4 {
    fn new(key: &[u8]) -> Self {
        let mut s = [0u8; 256];
        s.iter_mut().enumerate().for_each(|(i, x)| *x = i as u8);
        let mut j = 0u8;
        for i in 0..256 {
            j = j.wrapping_add(s[i]).wrapping_add(key[i % key.len()]);
            s.swap(i, usize::from(j));
        }
        Rc4 { s, i: 0, j: 0 }
    }
    fn apply(&mut self, data: &mut [u8]) {
        for b in data {
            self.i = self.i.wrapping_add(1);
            self.j = self.j.wrapping_add(self.s[usize::from(self.i)]);
            self.s.swap(usize::from(self.i), usize::from(self.j));
            let k = self.s[usize::from(self.i)].wrapping_add(self.s[usize::from(self.j)]);
            *b ^= self.s[usize::from(k)];
        }
    }
    /// The cipher for one direction: the first 1024 bytes of RC4 are thrown away.
    fn keyed(label: &[u8], secret: &[u8], skey: &[u8]) -> Self {
        let mut c = Rc4::new(&hash(&[label, secret, skey]));
        c.apply(&mut [0u8; 1024]);
        c
    }
}

// ---------------------------------------------------------------- Diffie-Hellman

/// 768-bit numbers, least significant limb first.
type Num = [u64; 12];

/// The group everyone uses (generator 2).
const P: Num = [
    0x0000000000090563,
    0xF44C42E9A63A3621,
    0xE485B576625E7EC6,
    0x4FE1356D6D51C245,
    0x302B0A6DF25F1437,
    0xEF9519B3CD3A431B,
    0x514A08798E3404DD,
    0x020BBEA63B139B22,
    0x29024E088A67CC74,
    0xC4C6628B80DC1CD1,
    0xC90FDAA22168C234,
    0xFFFFFFFFFFFFFFFF,
];

fn less(a: &Num, b: &Num) -> bool {
    a.iter().rev().lt(b.iter().rev())
}

/// `a - b`, wrapping.
fn sub(a: &Num, b: &Num) -> Num {
    let mut out = [0; 12];
    let mut borrow = false;
    for i in 0..12 {
        let (x, c1) = a[i].overflowing_sub(b[i]);
        let (x, c2) = x.overflowing_sub(u64::from(borrow));
        out[i] = x;
        borrow = c1 || c2;
    }
    out
}

/// `2a mod p` for `a < p`.
fn double(a: &Num) -> Num {
    let mut out = [0; 12];
    let mut carry = 0;
    for i in 0..12 {
        out[i] = (a[i] << 1) | carry;
        carry = a[i] >> 63;
    }
    if carry != 0 || !less(&out, &P) {
        sub(&out, &P)
    } else {
        out
    }
}

/// Montgomery product `a * b / 2^768 mod p`.
fn mont(a: &Num, b: &Num, neg_inv: u64) -> Num {
    let mut t = [0u64; 14];
    for &bi in b {
        let mut carry = 0u128;
        for j in 0..12 {
            let x = u128::from(t[j]) + u128::from(a[j]) * u128::from(bi) + carry;
            t[j] = x as u64;
            carry = x >> 64;
        }
        let x = u128::from(t[12]) + carry;
        t[12] = x as u64;
        t[13] = (x >> 64) as u64;

        let m = t[0].wrapping_mul(neg_inv);
        let mut carry = (u128::from(t[0]) + u128::from(m) * u128::from(P[0])) >> 64;
        for j in 1..12 {
            let x = u128::from(t[j]) + u128::from(m) * u128::from(P[j]) + carry;
            t[j - 1] = x as u64;
            carry = x >> 64;
        }
        let x = u128::from(t[12]) + carry;
        t[11] = x as u64;
        t[12] = t[13] + (x >> 64) as u64;
    }
    let mut out = [0; 12];
    out.copy_from_slice(&t[..12]);
    if t[12] != 0 || !less(&out, &P) {
        sub(&out, &P)
    } else {
        out
    }
}

/// `base ^ exp mod p` for `base < p`, `exp` big-endian. Not constant-time.
fn pow_mod(base: &Num, exp: &[u8]) -> Num {
    // Newton's iteration doubles the number of correct low bits of the inverse each time
    let mut inv = 1u64;
    for _ in 0..6 {
        inv = inv.wrapping_mul(2u64.wrapping_sub(P[0].wrapping_mul(inv)));
    }
    let neg_inv = inv.wrapping_neg();
    let mut one: Num = [0; 12];
    one[0] = 1;
    let mut r = one;
    (0..768).for_each(|_| r = double(&r)); // 2^768 mod p: one, in Montgomery form
    let mut r2 = r;
    (0..768).for_each(|_| r2 = double(&r2));
    let base = mont(base, &r2, neg_inv);
    let mut acc = r;
    for byte in exp {
        for bit in (0..8).rev() {
            acc = mont(&acc, &acc, neg_inv);
            if byte >> bit & 1 == 1 {
                acc = mont(&acc, &base, neg_inv);
            }
        }
    }
    mont(&acc, &one, neg_inv)
}

fn to_bytes(n: &Num) -> [u8; KEY_LEN] {
    let mut out = [0; KEY_LEN];
    for (chunk, limb) in out.chunks_mut(8).zip(n.iter().rev()) {
        chunk.copy_from_slice(&limb.to_be_bytes());
    }
    out
}

fn from_bytes(b: &[u8]) -> Num {
    let mut n = [0; 12];
    for (chunk, limb) in b.chunks(8).zip(n.iter_mut().rev()) {
        *limb = u64::from_be_bytes(chunk.try_into().expect("96 bytes"));
    }
    n
}

struct Keys {
    private: [u8; 20],
    public: [u8; KEY_LEN],
}

impl Keys {
    fn generate() -> Self {
        let mut private = [0; 20];
        random(&mut private);
        let mut two = [0; 12];
        two[0] = 2;
        Keys { private, public: to_bytes(&pow_mod(&two, &private)) }
    }
    fn shared(&self, theirs: &[u8]) -> io::Result<[u8; KEY_LEN]> {
        let y = from_bytes(theirs);
        let mut one = [0; 12];
        one[0] = 1;
        // 0, 1 and p-1 (and anything outside the group) would make the secret guessable
        if !less(&one, &y) || !less(&y, &sub(&P, &one)) {
            return Err(bad("unusable public key"));
        }
        Ok(to_bytes(&pow_mod(&y, &self.private)))
    }
}

// ---------------------------------------------------------------- the stream

/// A connection that may be encrypted. Reads and writes are transparent either way.
pub struct Secured<IO> {
    io: IO,
    rx: Option<Box<Rc4>>,
    tx: Option<Box<Rc4>>,
    /// Plaintext already taken off the wire, to be read first.
    early: Vec<u8>,
    early_pos: usize,
    /// Encrypted bytes accepted from the caller but not yet written.
    out: Vec<u8>,
    sent: usize,
}

impl<IO> Secured<IO> {
    /// A plaintext connection; `early` is whatever was already read from it.
    pub fn plain(io: IO, early: Vec<u8>) -> Self {
        Secured { io, rx: None, tx: None, early, early_pos: 0, out: Vec::new(), sent: 0 }
    }
    /// Is the traffic encrypted? (A handshake can also settle on plaintext.)
    pub fn is_encrypted(&self) -> bool {
        self.tx.is_some()
    }
    pub fn get_ref(&self) -> &IO {
        &self.io
    }
}

impl<IO: AsyncRead + Unpin> AsyncRead for Secured<IO> {
    fn poll_read(self: Pin<&mut Self>, cx: &mut Context<'_>, buf: &mut ReadBuf<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        if me.early_pos < me.early.len() {
            let n = buf.remaining().min(me.early.len() - me.early_pos);
            buf.put_slice(&me.early[me.early_pos..me.early_pos + n]);
            me.early_pos += n;
            if me.early_pos == me.early.len() {
                me.early = Vec::new();
                me.early_pos = 0;
            }
            return Poll::Ready(Ok(()));
        }
        let before = buf.filled().len();
        ready!(Pin::new(&mut me.io).poll_read(cx, buf))?;
        if let Some(c) = &mut me.rx {
            c.apply(&mut buf.filled_mut()[before..]);
        }
        Poll::Ready(Ok(()))
    }
}

impl<IO: AsyncWrite + Unpin> Secured<IO> {
    fn poll_drain(&mut self, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        while self.sent < self.out.len() {
            let n = ready!(Pin::new(&mut self.io).poll_write(cx, &self.out[self.sent..]))?;
            if n == 0 {
                return Poll::Ready(Err(io::ErrorKind::WriteZero.into()));
            }
            self.sent += n;
        }
        self.out.clear();
        self.sent = 0;
        Poll::Ready(Ok(()))
    }
}

impl<IO: AsyncWrite + Unpin> AsyncWrite for Secured<IO> {
    fn poll_write(self: Pin<&mut Self>, cx: &mut Context<'_>, data: &[u8]) -> Poll<io::Result<usize>> {
        let me = self.get_mut();
        ready!(me.poll_drain(cx))?;
        let Some(c) = &mut me.tx else { return Pin::new(&mut me.io).poll_write(cx, data) };
        // the keystream moves on as we encrypt, so what is encrypted here counts as written
        let n = data.len().min(64 * 1024);
        me.out.extend_from_slice(&data[..n]);
        c.apply(&mut me.out);
        if let Poll::Ready(Err(e)) = me.poll_drain(cx) {
            return Poll::Ready(Err(e));
        }
        Poll::Ready(Ok(n))
    }
    fn poll_flush(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        ready!(me.poll_drain(cx))?;
        Pin::new(&mut me.io).poll_flush(cx)
    }
    fn poll_shutdown(self: Pin<&mut Self>, cx: &mut Context<'_>) -> Poll<io::Result<()>> {
        let me = self.get_mut();
        ready!(me.poll_drain(cx))?;
        Pin::new(&mut me.io).poll_shutdown(cx)
    }
}

// ---------------------------------------------------------------- handshakes

/// Buffered reading during a handshake; what is left over belongs to the stream that follows.
struct Incoming<IO> {
    io: IO,
    buf: Vec<u8>,
}

impl<IO: AsyncRead + Unpin> Incoming<IO> {
    async fn fill(&mut self) -> io::Result<()> {
        let mut chunk = [0u8; 1024];
        let n = self.io.read(&mut chunk).await?;
        if n == 0 {
            return Err(io::ErrorKind::UnexpectedEof.into());
        }
        self.buf.extend_from_slice(&chunk[..n]);
        Ok(())
    }
    async fn take(&mut self, n: usize) -> io::Result<Vec<u8>> {
        while self.buf.len() < n {
            self.fill().await?;
        }
        Ok(self.buf.drain(..n).collect())
    }
    /// Discard everything up to and including `mark`, which must start within `MAX_PAD` bytes.
    async fn skip_past(&mut self, mark: &[u8]) -> io::Result<()> {
        loop {
            if let Some(at) = self.buf.windows(mark.len()).position(|w| w == mark) {
                if at > MAX_PAD {
                    break;
                }
                self.buf.drain(..at + mark.len());
                return Ok(());
            }
            if self.buf.len() >= MAX_PAD + mark.len() {
                break;
            }
            self.fill().await?;
        }
        Err(bad("encrypted handshake: lost synchronisation"))
    }
    async fn decrypt(&mut self, c: &mut Rc4, n: usize) -> io::Result<Vec<u8>> {
        let mut b = self.take(n).await?;
        c.apply(&mut b);
        Ok(b)
    }
    /// A 16-bit length followed by that much padding.
    async fn skip_padding(&mut self, c: &mut Rc4) -> io::Result<()> {
        let len = self.decrypt(c, 2).await?;
        let len = usize::from(u16::from_be_bytes([len[0], len[1]]));
        if len > MAX_PAD {
            return Err(bad("encrypted handshake: padding too long"));
        }
        self.decrypt(c, len).await?;
        Ok(())
    }
}

fn xor(a: [u8; 20], b: [u8; 20]) -> [u8; 20] {
    std::array::from_fn(|i| a[i] ^ b[i])
}

/// Encrypt a connection we opened, for the torrent `info_hash`. With `require` the peer must take
/// RC4; otherwise it may settle for plaintext after the handshake.
pub async fn initiate<IO>(io: IO, info_hash: &[u8; 20], require: bool) -> io::Result<Secured<IO>>
where
    IO: AsyncRead + AsyncWrite + Unpin,
{
    let keys = Keys::generate();
    let mut r = Incoming { io, buf: Vec::new() };
    let mut msg = keys.public.to_vec();
    msg.extend(padding());
    r.io.write_all(&msg).await?;
    r.io.flush().await?;

    let secret = keys.shared(&r.take(KEY_LEN).await?)?;
    let mut tx = Rc4::keyed(b"keyA", &secret, info_hash);
    let mut rx = Rc4::keyed(b"keyB", &secret, info_hash);
    let provide = if require { RC4 } else { RC4 | PLAINTEXT };
    let mut enc = vec![0u8; 8]; // VC
    enc.extend(provide.to_be_bytes());
    enc.extend([0; 4]); // no padC, no initial payload
    tx.apply(&mut enc);
    let mut msg = hash(&[b"req1", &secret]).to_vec();
    msg.extend(xor(hash(&[b"req2", info_hash]), hash(&[b"req3", &secret])));
    msg.extend(enc);
    r.io.write_all(&msg).await?;
    r.io.flush().await?;

    // their padding is followed by the encrypted VC: eight zeros, so the keystream itself
    let mut vc = [0u8; 8];
    rx.apply(&mut vc);
    r.skip_past(&vc).await?;
    let select = r.decrypt(&mut rx, 4).await?;
    let select = u32::from_be_bytes(select.try_into().expect("4 bytes"));
    r.skip_padding(&mut rx).await?;
    let mut out = Secured::plain(r.io, r.buf);
    match select {
        RC4 => {
            rx.apply(&mut out.early);
            out.rx = Some(Box::new(rx));
            out.tx = Some(Box::new(tx));
        }
        PLAINTEXT if !require => {}
        _ => return Err(bad("encrypted handshake: peer chose a method we did not offer")),
    }
    Ok(out)
}

/// Answer an encrypted connection. `early` is what was already read from it; `torrents` are the
/// info-hashes we serve. Returns the stream and the info-hash the peer asked for.
pub async fn accept<IO>(
    io: IO,
    early: Vec<u8>,
    torrents: &[[u8; 20]],
    require: bool,
) -> io::Result<(Secured<IO>, [u8; 20])>
where
    IO: AsyncRead + AsyncWrite + Unpin,
{
    let mut r = Incoming { io, buf: early };
    let theirs = r.take(KEY_LEN).await?;
    let keys = Keys::generate();
    let secret = keys.shared(&theirs)?;
    let mut msg = keys.public.to_vec();
    msg.extend(padding());
    r.io.write_all(&msg).await?;
    r.io.flush().await?;

    r.skip_past(&hash(&[b"req1", &secret])).await?;
    let asked: [u8; 20] = r.take(20).await?.try_into().expect("20 bytes");
    let asked = xor(asked, hash(&[b"req3", &secret]));
    let info_hash = *torrents
        .iter()
        .find(|h| hash(&[b"req2", *h]) == asked)
        .ok_or_else(|| bad("encrypted handshake: unknown torrent"))?;
    let mut rx = Rc4::keyed(b"keyA", &secret, &info_hash);
    let mut tx = Rc4::keyed(b"keyB", &secret, &info_hash);
    if r.decrypt(&mut rx, 8).await? != [0; 8] {
        return Err(bad("encrypted handshake: verification failed"));
    }
    let provide = r.decrypt(&mut rx, 4).await?;
    let provide = u32::from_be_bytes(provide.try_into().expect("4 bytes"));
    r.skip_padding(&mut rx).await?;
    let len = r.decrypt(&mut rx, 2).await?;
    // the initial payload is encrypted whatever is chosen for what follows
    let initial = r.decrypt(&mut rx, usize::from(u16::from_be_bytes([len[0], len[1]]))).await?;
    let select = if provide & RC4 != 0 {
        RC4
    } else if provide & PLAINTEXT != 0 && !require {
        PLAINTEXT
    } else {
        return Err(bad("encrypted handshake: no method in common"));
    };
    let mut msg = vec![0u8; 8];
    msg.extend(select.to_be_bytes());
    msg.extend([0; 2]); // no padD
    tx.apply(&mut msg);
    r.io.write_all(&msg).await?;
    r.io.flush().await?;

    let mut rest = r.buf;
    let mut out = Secured::plain(r.io, initial);
    if select == RC4 {
        rx.apply(&mut rest);
        out.rx = Some(Box::new(rx));
        out.tx = Some(Box::new(tx));
    }
    out.early.extend(rest);
    Ok((out, info_hash))
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hex(b: &[u8]) -> String {
        b.iter().map(|b| format!("{b:02x}")).collect()
    }

    /// Expected values computed with Python's `pow`.
    #[test]
    fn the_key_exchange_matches_an_independent_calculation() {
        let key =
            |s: &str| -> [u8; 20] { std::array::from_fn(|i| u8::from_str_radix(&s[2 * i..2 * i + 2], 16).unwrap()) };
        let mut two = [0; 12];
        two[0] = 2;
        let a = key("0123456789abcdef0123456789abcdef01234567");
        let b = key("89abcdef0123456789abcdef0123456789abcdef");
        let ya = pow_mod(&two, &a);
        assert_eq!(hex(&to_bytes(&ya)), "6fd4bc7aa649593205ec30348a3ccc737b61fa01e9e1762c2c53eb69033afecbdf7c13b8ac3643af78d0760b0f42db009f2b96c970f009d060faf617f117d0f1c221cea0561b9a86e852fc70a6f09ad0f82378603aa5e56b811deb3f534bf276");
        let yb = Keys { private: b, public: to_bytes(&pow_mod(&two, &b)) };
        assert_eq!(hex(&yb.shared(&to_bytes(&ya)).unwrap()), "8ae32f5b17d252f89470aa6f8905ef4adfa8256ea47994e0e0a13e43bd79a740462a70cdf129f2b192c6e93408b643279edc60f5237a9733be33d11b2f3d5ded2b98954d3eedfa540cc35a3ba1661f9ec9ac4dc0b016f20b9d31932ef9e67342");
    }

    #[test]
    fn degenerate_public_keys_are_refused() {
        let k = Keys::generate();
        let mut one = [0; 12];
        one[0] = 1;
        for y in [[0; 12], one, sub(&P, &one), P, [u64::MAX; 12]] {
            assert!(k.shared(&to_bytes(&y)).is_err());
        }
    }

    #[test]
    fn rc4_matches_the_published_vector() {
        let mut d = *b"Plaintext";
        Rc4::new(b"Key").apply(&mut d);
        assert_eq!(hex(&d), "bbf316e8d940af0ad3");
    }

    const IH: [u8; 20] = [7; 20];

    async fn pair(
        a_requires: bool,
        b_requires: bool,
    ) -> (Secured<tokio::io::DuplexStream>, Secured<tokio::io::DuplexStream>) {
        // Both sides send a key and padding (608 bytes at most) before reading it all, so the pipe
        // must hold that much, as any socket does. It is still small enough to split the data.
        let (a, b) = tokio::io::duplex(700);
        let (a, b) = tokio::join!(initiate(a, &IH, a_requires), accept(b, Vec::new(), &[[1; 20], IH], b_requires));
        let (b, ih) = b.unwrap();
        assert_eq!(ih, IH);
        (a.unwrap(), b)
    }

    #[tokio::test]
    async fn the_two_sides_agree_and_data_crosses_both_ways() {
        for round in 0..20 {
            let (mut a, mut b) = pair(round % 2 == 0, round % 3 == 0).await;
            assert!(a.is_encrypted() && b.is_encrypted());
            let data: Vec<u8> = (0..100_000u32).map(|i| (i * 7 + round) as u8).collect();
            let (d1, d2) = (data.clone(), data.clone());
            let send = async {
                a.write_all(&d1).await.unwrap();
                a.flush().await.unwrap();
                let mut back = vec![0; d1.len()];
                a.read_exact(&mut back).await.unwrap();
                assert_eq!(back, d1);
            };
            let echo = async {
                let mut got = vec![0; d2.len()];
                b.read_exact(&mut got).await.unwrap();
                assert_eq!(got, d2);
                b.write_all(&got).await.unwrap();
                b.flush().await.unwrap();
            };
            tokio::join!(send, echo);
        }
    }

    #[tokio::test]
    async fn an_unknown_torrent_is_turned_away() {
        let (a, b) = tokio::io::duplex(4096);
        let other = [[9; 20]];
        let serve = async { accept(b, Vec::new(), &other, false).await.map(|_| ()) };
        let (a, b) = tokio::join!(initiate(a, &IH, false), serve);
        assert!(a.is_err() && b.is_err());
    }
}
