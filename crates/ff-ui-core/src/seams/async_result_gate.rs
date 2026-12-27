//! Pure identity gate for async completions (`AsyncResultGate.h`).

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AsyncResultToken {
    pub request: u64,
    pub source: u64,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct AsyncResultGate {
    current: AsyncResultToken,
}

impl AsyncResultGate {
    #[must_use]
    pub const fn new() -> Self {
        Self {
            current: AsyncResultToken {
                request: 0,
                source: 0,
            },
        }
    }

    pub fn begin(&mut self, source: u64) -> AsyncResultToken {
        self.current.source = source;
        self.current.request = Self::next_request(self.current.request);
        self.current
    }

    pub fn invalidate(&mut self, source: u64) -> AsyncResultToken {
        self.begin(source)
    }

    #[must_use]
    pub const fn accept(&self, token: AsyncResultToken) -> bool {
        token.request != 0
            && token.request == self.current.request
            && token.source == self.current.source
    }

    #[must_use]
    pub const fn current(&self) -> AsyncResultToken {
        self.current
    }

    const fn next_request(current: u64) -> u64 {
        let next = current.wrapping_add(1);
        if next == 0 { 1 } else { next }
    }
}
