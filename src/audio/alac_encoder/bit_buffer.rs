pub struct BitBuffer<'a> {
    pub buffer: &'a mut [u8],
    pub position: usize,
}

impl<'a> BitBuffer<'a> {
    pub fn new(buffer: &'a mut [u8]) -> BitBuffer<'a> {
        BitBuffer {
            buffer,
            position: 0,
        }
    }

    pub fn len(&self) -> usize {
        self.buffer.len()
    }

    pub fn write_lte25(&mut self, bit_values: u32, num_bits: usize) {
        debug_assert!(num_bits > 0 && num_bits <= 25);
        self.write(bit_values, num_bits);
    }

    /// Write the low `num_bits` of `bit_values`, most significant first,
    /// leaving the surrounding bits as they were.
    pub fn write(&mut self, bit_values: u32, num_bits: usize) {
        debug_assert!(num_bits > 0 && num_bits <= 32);

        let mut left = num_bits;
        while left > 0 {
            let free = 8 - (self.position & 7);
            let take = free.min(left);
            let shift = free - take;
            let mask = ((1u16 << take) - 1) as u8;
            let bits = (bit_values >> (left - take)) as u8 & mask;
            let byte = &mut self.buffer[self.position >> 3];
            *byte = (*byte & !(mask << shift)) | (bits << shift);
            self.position += take;
            left -= take;
        }
    }

    /// Align bit buffer to next byte boundary, writing zeros if requested
    pub fn byte_align(&mut self) {
        let bit = self.position & 7;

        if bit == 0 {
            return;
        }

        self.write_lte25(0, 8 - bit);
    }

    pub fn position(&self) -> usize {
        self.position
    }

    pub fn set_position(&mut self, position: usize) {
        self.position = position;
    }
}
