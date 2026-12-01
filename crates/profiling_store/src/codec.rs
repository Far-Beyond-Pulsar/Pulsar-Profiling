//! Little-endian and variable-length integer encoding for block payloads.

#[derive(Default)]
pub(crate) struct Enc(pub Vec<u8>);

impl Enc {
    pub fn u8(&mut self, v: u8) {
        self.0.push(v);
    }
    pub fn u32(&mut self, v: u32) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    pub fn u64(&mut self, v: u64) {
        self.0.extend_from_slice(&v.to_le_bytes());
    }
    /// LEB128.
    #[inline]
    pub fn var(&mut self, mut v: u64) {
        while v >= 0x80 {
            self.0.push((v as u8) | 0x80);
            v >>= 7;
        }
        self.0.push(v as u8);
    }
    /// Zigzag LEB128.
    #[inline]
    pub fn ivar(&mut self, v: i64) {
        self.var(((v << 1) ^ (v >> 63)) as u64);
    }
    /// A signed difference of two unsigned values, wrapping.
    #[inline]
    pub fn delta(&mut self, previous: u64, next: u64) {
        self.ivar(next.wrapping_sub(previous) as i64);
    }
    pub fn str(&mut self, s: &str) {
        self.var(s.len() as u64);
        self.0.extend_from_slice(s.as_bytes());
    }
    pub fn opt(&mut self, v: Option<u64>) {
        match v {
            Some(v) => {
                self.u8(1);
                self.var(v);
            }
            None => self.u8(0),
        }
    }
}

/// Reads what [`Enc`] wrote. Every read is checked: a truncated or corrupt
/// block yields an error, never a panic.
pub(crate) struct Dec<'a> {
    data: &'a [u8],
}

#[derive(Debug, Clone, Copy)]
pub(crate) struct Corrupt;

pub(crate) type DecResult<T> = Result<T, Corrupt>;

impl<'a> Dec<'a> {
    pub fn new(data: &'a [u8]) -> Self {
        Self { data }
    }

    pub fn take(&mut self, n: usize) -> DecResult<&'a [u8]> {
        if self.data.len() < n {
            return Err(Corrupt);
        }
        let (head, tail) = self.data.split_at(n);
        self.data = tail;
        Ok(head)
    }
    pub fn is_empty(&self) -> bool {
        self.data.is_empty()
    }

    pub fn u8(&mut self) -> DecResult<u8> {
        Ok(self.take(1)?[0])
    }
    pub fn u32(&mut self) -> DecResult<u32> {
        Ok(u32::from_le_bytes(
            self.take(4)?.try_into().map_err(|_| Corrupt)?,
        ))
    }
    pub fn u64(&mut self) -> DecResult<u64> {
        Ok(u64::from_le_bytes(
            self.take(8)?.try_into().map_err(|_| Corrupt)?,
        ))
    }
    #[inline]
    pub fn var(&mut self) -> DecResult<u64> {
        // Fast path: most values are one byte.
        let first = self.u8()?;
        if first < 0x80 {
            return Ok(u64::from(first));
        }
        let mut value = u64::from(first & 0x7f);
        let mut shift = 7;
        loop {
            let byte = self.u8()?;
            if shift >= 64 {
                return Err(Corrupt);
            }
            value |= u64::from(byte & 0x7f) << shift;
            if byte < 0x80 {
                return Ok(value);
            }
            shift += 7;
        }
    }
    #[inline]
    pub fn ivar(&mut self) -> DecResult<i64> {
        let v = self.var()?;
        Ok(((v >> 1) as i64) ^ -((v & 1) as i64))
    }
    #[inline]
    pub fn delta(&mut self, previous: u64) -> DecResult<u64> {
        Ok(previous.wrapping_add(self.ivar()? as u64))
    }
    pub fn var32(&mut self) -> DecResult<u32> {
        u32::try_from(self.var()?).map_err(|_| Corrupt)
    }
    /// A count of items still to be read, each at least one byte long: a
    /// corrupt count cannot make a caller allocate more than the block holds.
    pub fn count(&mut self) -> DecResult<usize> {
        let n = self.var()? as usize;
        if n > self.data.len() {
            return Err(Corrupt);
        }
        Ok(n)
    }
    pub fn str(&mut self) -> DecResult<String> {
        let n = self.count()?;
        Ok(String::from_utf8_lossy(self.take(n)?).into_owned())
    }
    pub fn opt(&mut self) -> DecResult<Option<u64>> {
        Ok(match self.u8()? {
            0 => None,
            _ => Some(self.var()?),
        })
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn values_round_trip_and_truncation_is_an_error() {
        let mut e = Enc::default();
        for v in [0, 1, 127, 128, 300, u64::from(u32::MAX), u64::MAX] {
            e.var(v);
        }
        for v in [0i64, -1, 1, i64::MIN, i64::MAX] {
            e.ivar(v);
        }
        e.delta(10, 3);
        e.str("héllo");
        e.opt(None);
        e.opt(Some(9));
        let mut d = Dec::new(&e.0);
        for v in [0, 1, 127, 128, 300, u64::from(u32::MAX), u64::MAX] {
            assert_eq!(d.var().unwrap(), v);
        }
        for v in [0i64, -1, 1, i64::MIN, i64::MAX] {
            assert_eq!(d.ivar().unwrap(), v);
        }
        assert_eq!(d.delta(10).unwrap(), 3);
        assert_eq!(d.str().unwrap(), "héllo");
        assert_eq!(d.opt().unwrap(), None);
        assert_eq!(d.opt().unwrap(), Some(9));
        assert!(d.var().is_err());
        let mut short = Dec::new(&e.0[..e.0.len() - 1]);
        assert!(std::iter::from_fn(|| short.u8().ok()).count() > 0);
    }
}
