use rand::random;
use std::sync::{Mutex, OnceLock};
use std::time::{SystemTime, UNIX_EPOCH};

const BATCH_ID_COUNTER_BITS: u32 = 6;
const BATCH_ID_PROCESS_ENTROPY_BITS: u32 = 16;
const BATCH_ID_SUFFIX_BITS: u32 = BATCH_ID_COUNTER_BITS + BATCH_ID_PROCESS_ENTROPY_BITS;
const BATCH_ID_COUNTER_MASK: u16 = (1u16 << BATCH_ID_COUNTER_BITS) - 1;

#[derive(Debug)]
struct BatchIdGenerator {
    last_millis: u64,
    counter: u16,
    process_entropy: u16,
}

impl BatchIdGenerator {
    fn new() -> Self {
        Self {
            last_millis: 0,
            counter: 0,
            process_entropy: random::<u16>(),
        }
    }

    fn next_ids(&mut self, count: usize) -> Vec<i64> {
        let mut ids = Vec::with_capacity(count);
        for _ in 0..count {
            let now_millis = SystemTime::now()
                .duration_since(UNIX_EPOCH)
                .expect("system time before unix epoch")
                .as_millis() as u64;
            if now_millis > self.last_millis {
                self.last_millis = now_millis;
                self.counter = 0;
            } else if self.counter >= BATCH_ID_COUNTER_MASK {
                self.last_millis = self.last_millis.saturating_add(1);
                self.counter = 0;
            }

            let id = ((self.last_millis as i64) << BATCH_ID_SUFFIX_BITS)
                | ((self.process_entropy as i64) << BATCH_ID_COUNTER_BITS)
                | (self.counter as i64);
            self.counter = self.counter.saturating_add(1);
            ids.push(id);
        }
        ids
    }

    /// Every later id exceeds `floor`, whatever this host's clock says.
    fn raise_floor(&mut self, floor: i64) {
        let floor_millis = (floor.max(0) >> BATCH_ID_SUFFIX_BITS) as u64;
        if floor_millis >= self.last_millis {
            self.last_millis = floor_millis.saturating_add(1);
            self.counter = 0;
        }
    }
}

fn generator() -> &'static Mutex<BatchIdGenerator> {
    static GENERATOR: OnceLock<Mutex<BatchIdGenerator>> = OnceLock::new();
    GENERATOR.get_or_init(|| Mutex::new(BatchIdGenerator::new()))
}

pub fn next_batch_ids(count: usize) -> Vec<i64> {
    generator()
        .lock()
        .expect("batch id generator lock poisoned")
        .next_ids(count)
}

/// Ids order a task's results, and they come from the wall clock. A sampler
/// resuming on a host whose clock is behind the previous one must still
/// produce ids above its checkpoint cursor, or their results are never read.
pub fn raise_batch_id_floor(floor: i64) {
    generator()
        .lock()
        .expect("batch id generator lock poisoned")
        .raise_floor(floor);
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn ids_exceed_a_floor_ahead_of_this_hosts_clock() {
        let mut generator = BatchIdGenerator::new();
        let now = generator.next_ids(1)[0];
        // Another host's ids, an hour ahead of this clock.
        let floor = now + ((3_600_000i64) << BATCH_ID_SUFFIX_BITS);
        generator.raise_floor(floor);
        let ids = generator.next_ids(200);
        assert!(ids.iter().all(|&id| id > floor));
        assert!(ids.windows(2).all(|w| w[0] < w[1]));
        // A floor below the generator's position changes nothing.
        let last = *ids.last().unwrap();
        generator.raise_floor(now);
        assert!(generator.next_ids(1)[0] > last);
    }
}
