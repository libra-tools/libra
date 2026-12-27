//! Ordered frame transport with conservative candidate certificates.

use std::{
    cell::{Cell, RefCell},
    collections::VecDeque,
    io::{self, Read, Write},
    rc::Rc,
    sync::{Arc, Mutex},
};

use super::{
    BLOCK, CONTEXT, CountInput, MAX_WIDTH, Rule, Stage, Stats, StreamCompletion, StreamingRedactor,
    candidate_index, finish, invalid,
};

// A candidate activates filters for its entire frame. Keep that region
// small for sparse inputs without changing the index's required lookahead.
const SOURCE_FRAME: usize = 16 * 1024;
const OUTPUT_FRAME: usize = 16 * 1024;
const FRAME_BUDGET: usize = 2 * 1024 * 1024;
const MAX_SPANS: usize = 64;

#[derive(Clone)]
struct Budget(Rc<Cell<usize>>);

struct Lease {
    budget: Budget,
    bytes: usize,
}

impl Budget {
    fn reserve(&self, bytes: usize) -> io::Result<Lease> {
        let live = self
            .0
            .get()
            .checked_add(bytes)
            .ok_or_else(|| invalid("frame budget overflow"))?;
        if live > FRAME_BUDGET {
            return Err(io::Error::other(
                "stream frame budget exhausted; no completion issued",
            ));
        }
        self.0.set(live);
        Ok(Lease {
            budget: self.clone(),
            bytes,
        })
    }
}

impl Drop for Lease {
    fn drop(&mut self) {
        self.budget.0.set(self.budget.0.get() - self.bytes);
    }
}

struct Packet {
    bytes: Vec<u8>,
    start: usize,
    mask: u64,
    _lease: Lease,
}

impl Packet {
    fn new(budget: &Budget, capacity: usize) -> io::Result<Self> {
        let lease = budget.reserve(capacity)?;
        let mut bytes = Vec::new();
        bytes
            .try_reserve_exact(capacity)
            .map_err(|_| io::Error::other("cannot allocate stream frame"))?;
        Ok(Self {
            bytes,
            start: 0,
            mask: 0,
            _lease: lease,
        })
    }
    fn data(&self) -> &[u8] {
        &self.bytes[self.start..]
    }
}

trait PacketRead {
    fn next_packet(&mut self) -> io::Result<Option<Packet>>;
}

struct Source<R> {
    input: R,
    carry: Vec<u8>,
    eof: bool,
    index: Arc<candidate_index::Index>,
    budget: Budget,
}

impl<R: Read> Source<CountInput<R>> {
    fn new(engine: &StreamingRedactor, input: R, stats: Arc<Mutex<Stats>>, budget: Budget) -> Self {
        Self {
            input: CountInput { input, stats },
            carry: Vec::with_capacity(engine.index.lookahead),
            eof: false,
            index: engine.index.clone(),
            budget,
        }
    }
}

impl<R: Read> PacketRead for Source<R> {
    fn next_packet(&mut self) -> io::Result<Option<Packet>> {
        if self.eof && self.carry.is_empty() {
            return Ok(None);
        }
        let target = SOURCE_FRAME + self.index.lookahead;
        let mut packet = Packet::new(&self.budget, target)?;
        packet.bytes.extend_from_slice(&self.carry);
        self.carry.clear();
        let mut filled = packet.bytes.len();
        packet.bytes.resize(target, 0);
        while !self.eof && filled < target {
            let end = (filled + BLOCK).min(target);
            let count = match self.input.read(&mut packet.bytes[filled..end]) {
                Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                result => result?,
            };
            self.eof = count == 0;
            filled += count;
        }
        packet.bytes.truncate(filled);
        if packet.bytes.is_empty() {
            return Ok(None);
        }
        packet.mask = self.index.candidates(&packet.bytes) | self.index.mutation_unsafe;
        if packet.bytes.len() > SOURCE_FRAME {
            self.carry.extend_from_slice(&packet.bytes[SOURCE_FRAME..]);
            packet.bytes.truncate(SOURCE_FRAME);
        }
        Ok(Some(packet))
    }
}

struct Adapter<'a> {
    input: Box<dyn PacketRead + 'a>,
    current: Option<Packet>,
    last_mask: Rc<Cell<u64>>,
}

impl Adapter<'_> {
    fn peek(&mut self) -> io::Result<Option<u64>> {
        if self.current.is_none() {
            self.current = self.input.next_packet()?;
        }
        if self
            .current
            .as_ref()
            .is_some_and(|packet| packet.data().is_empty())
        {
            return Err(io::Error::other("empty intermediate stream frame"));
        }
        Ok(self.current.as_ref().map(|packet| packet.mask))
    }
}

impl Read for Adapter<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        if output.is_empty() || self.peek()?.is_none() {
            return Ok(0);
        }
        let packet = self
            .current
            .as_mut()
            .ok_or_else(|| io::Error::other("missing stream frame"))?;
        let count = output.len().min(packet.data().len());
        output[..count].copy_from_slice(&packet.data()[..count]);
        self.last_mask.set(packet.mask);
        packet.start += count;
        if packet.data().is_empty() {
            self.current = None;
        }
        Ok(count)
    }
}

struct SharedAdapter<'a>(Rc<RefCell<Adapter<'a>>>);

impl Read for SharedAdapter<'_> {
    fn read(&mut self, output: &mut [u8]) -> io::Result<usize> {
        self.0
            .try_borrow_mut()
            .map_err(|_| io::Error::other("stream adapter is already borrowed"))?
            .read(output)
    }
}

struct Span {
    bytes: usize,
    mask: u64,
}

pub(super) struct Evidence {
    spans: VecDeque<Span>,
    last_mask: Rc<Cell<u64>>,
    pub ready_mask: u64,
}

impl Evidence {
    pub fn append(&mut self, bytes: usize) -> io::Result<()> {
        if bytes == 0 {
            return Ok(());
        }
        let mask = self.last_mask.get();
        if let Some(last) = self.spans.back_mut().filter(|last| last.mask == mask) {
            last.bytes = last
                .bytes
                .checked_add(bytes)
                .ok_or_else(|| invalid("stream evidence count overflow"))?;
        } else {
            if self.spans.len() == MAX_SPANS {
                let left = self
                    .spans
                    .pop_front()
                    .ok_or_else(|| io::Error::other("missing evidence span"))?;
                let right = self
                    .spans
                    .front_mut()
                    .ok_or_else(|| io::Error::other("missing adjacent evidence span"))?;
                right.bytes = right
                    .bytes
                    .checked_add(left.bytes)
                    .ok_or_else(|| invalid("stream evidence count overflow"))?;
                right.mask |= left.mask;
            }
            self.spans.push_back(Span { bytes, mask });
        }
        Ok(())
    }
    pub fn consume(&mut self, mut bytes: usize) -> io::Result<()> {
        while bytes > 0 {
            let front = self
                .spans
                .front_mut()
                .ok_or_else(|| io::Error::other("stream evidence is shorter than its bytes"))?;
            let take = bytes.min(front.bytes);
            self.ready_mask |= front.mask;
            front.bytes -= take;
            bytes -= take;
            if front.bytes == 0 {
                self.spans.pop_front();
            }
        }
        Ok(())
    }
    fn pending_mask(&self) -> u64 {
        self.spans.iter().fold(0, |mask, span| mask | span.mask)
    }
}

struct Filter<'a> {
    stage: Stage<'a>,
    adapter: Rc<RefCell<Adapter<'a>>>,
    budget: Budget,
}

impl<'a> Filter<'a> {
    fn new(
        input: Box<dyn PacketRead + 'a>,
        rule: &Rule,
        index: usize,
        stats: Arc<Mutex<Stats>>,
        budget: Budget,
    ) -> Self {
        let last_mask = Rc::new(Cell::new(0));
        let adapter = Rc::new(RefCell::new(Adapter {
            input,
            current: None,
            last_mask: last_mask.clone(),
        }));
        let mut stage = Stage::new(Box::new(SharedAdapter(adapter.clone())), rule, index, stats);
        stage.evidence = Some(Evidence {
            spans: VecDeque::new(),
            last_mask,
            ready_mask: 0,
        });
        Self {
            stage,
            adapter,
            budget,
        }
    }

    fn peek(&self) -> io::Result<Option<u64>> {
        self.adapter
            .try_borrow_mut()
            .map_err(|_| io::Error::other("stream adapter is already borrowed"))?
            .peek()
    }

    fn evidence(&self) -> io::Result<&Evidence> {
        self.stage
            .evidence
            .as_ref()
            .ok_or_else(|| io::Error::other("missing stream frame evidence"))
    }

    fn pass_context(&mut self, data: &[u8]) -> io::Result<()> {
        #[cfg(test)]
        {
            super::lock(&self.stage.stats)?.bypassed[self.stage.index] += data.len();
        }
        let consumed = self
            .stage
            .base
            .checked_add(self.stage.context)
            .and_then(|count| count.checked_add(data.len()))
            .ok_or_else(|| invalid("stream bypass offset overflow"))?;
        let mut tail = [0; CONTEXT];
        let old = self.stage.context.min(CONTEXT);
        tail[..old]
            .copy_from_slice(&self.stage.buffer[self.stage.context - old..self.stage.context]);
        self.stage.buffer.clear();
        if data.len() >= CONTEXT {
            self.stage
                .buffer
                .extend_from_slice(&data[data.len() - CONTEXT..]);
        } else {
            let keep = old.min(CONTEXT - data.len());
            self.stage.buffer.extend_from_slice(&tail[old - keep..old]);
            self.stage.buffer.extend_from_slice(data);
        }
        self.stage.context = self.stage.buffer.len();
        self.stage.base = consumed - self.stage.context;
        Ok(())
    }

    fn release_pending(&mut self) -> io::Result<()> {
        self.stage.ready.clear();
        self.stage.ready_at = 0;
        if let Some(evidence) = &mut self.stage.evidence {
            evidence.ready_mask = 0;
        }
        self.stage
            .ready
            .extend_from_slice(&self.stage.buffer[self.stage.context..]);
        self.stage.consume(self.stage.buffer.len())
    }

    fn recover_clean(&mut self, bit: u64) -> io::Result<bool> {
        let pending = self.stage.buffer.len() - self.stage.context;
        if pending == 0 {
            return Ok(false);
        }
        if self.evidence()?.pending_mask() & bit == 0 {
            self.release_pending()?;
            return Ok(true);
        }
        if pending > MAX_WIDTH + CONTEXT || !self.peek()?.is_some_and(|mask| mask & bit == 0) {
            return Ok(false);
        }
        self.stage.compact()?;
        let boundary = self.stage.buffer.len();
        let target = boundary + self.stage.rule.width + CONTEXT;
        while !self.stage.eof && self.stage.buffer.len() < target {
            if self.peek()?.is_some_and(|mask| mask & bit != 0) {
                return Ok(false);
            }
            self.stage.read_more()?;
        }
        if self.stage.find_candidate(boundary).is_some() {
            return Ok(false);
        }
        self.release_pending()?;
        Ok(true)
    }
}

impl PacketRead for Filter<'_> {
    fn next_packet(&mut self) -> io::Result<Option<Packet>> {
        let bit = 1u64 << self.stage.index;
        let mut output: Option<Packet> = None;
        loop {
            if self.stage.ready_at < self.stage.ready.len() {
                if output.is_none() {
                    output = Some(Packet::new(&self.budget, OUTPUT_FRAME)?);
                }
                let packet = output
                    .as_mut()
                    .ok_or_else(|| io::Error::other("missing output frame"))?;
                let count = (OUTPUT_FRAME - packet.bytes.len())
                    .min(self.stage.ready.len() - self.stage.ready_at);
                packet.bytes.extend_from_slice(
                    &self.stage.ready[self.stage.ready_at..self.stage.ready_at + count],
                );
                packet.mask |= self.evidence()?.ready_mask;
                self.stage.ready_at += count;
                if packet.bytes.len() == OUTPUT_FRAME {
                    return Ok(output);
                }
                continue;
            }
            if self.stage.buffer.len() == self.stage.context
                && self.peek()?.is_some_and(|mask| mask & bit == 0)
            {
                if output.is_some() {
                    return Ok(output);
                }
                let packet = self
                    .adapter
                    .try_borrow_mut()
                    .map_err(|_| io::Error::other("stream adapter is already borrowed"))?
                    .current
                    .take()
                    .ok_or_else(|| io::Error::other("missing bypass frame"))?;
                self.pass_context(packet.data())?;
                return Ok(Some(packet));
            }
            if self.recover_clean(bit)? {
                continue;
            }
            if !self.stage.fill()? {
                return Ok(output);
            }
        }
    }
}

pub(super) fn redact<R: Read, W: Write>(
    engine: &StreamingRedactor,
    input: R,
    output: W,
) -> io::Result<StreamCompletion> {
    let stats = Arc::new(Mutex::new(Stats::new(engine.rules.len())));
    let budget = Budget(Rc::new(Cell::new(0)));
    let source = Source::new(engine, input, stats.clone(), budget.clone());
    drain(engine, source, output, stats, budget)
}

// A packet lease belongs to the local pipeline. Transfer only the owned
// frame and its original mask, in bounded groups to amortize wakeups.
type Group = VecDeque<(Vec<u8>, u64)>;
const GROUP_SIZE: usize = 8;

struct Indexed {
    groups: std::sync::mpsc::Receiver<Group>,
    current: Group,
    budget: Budget,
    stats: Arc<Mutex<Stats>>,
}

impl PacketRead for Indexed {
    fn next_packet(&mut self) -> io::Result<Option<Packet>> {
        if self.current.is_empty() {
            let Ok(group) = self.groups.recv() else {
                return Ok(None);
            };
            self.current = group;
        }
        let (bytes, mask) = self
            .current
            .pop_front()
            .ok_or_else(|| invalid("empty index group"))?;
        let lease = self.budget.reserve(bytes.capacity())?;
        let mut stats = super::lock(&self.stats)?;
        stats.input_bytes = stats
            .input_bytes
            .checked_add(bytes.len())
            .ok_or_else(|| invalid("stream input byte counter overflow"))?;
        Ok(Some(Packet {
            bytes,
            start: 0,
            mask,
            _lease: lease,
        }))
    }
}

pub(super) fn indexed<R: Read + Send, W: Write>(
    engine: &StreamingRedactor,
    input: R,
    output: W,
) -> io::Result<StreamCompletion> {
    let (send, groups) = std::sync::mpsc::sync_channel(2);
    std::thread::scope(|scope| {
        let worker = std::thread::Builder::new()
            .name("checkpoint-index".into())
            .spawn_scoped(scope, move || -> io::Result<()> {
                let mut source = Source {
                    input,
                    carry: Vec::with_capacity(engine.index.lookahead),
                    eof: false,
                    index: engine.index.clone(),
                    budget: Budget(Rc::new(Cell::new(0))),
                };
                loop {
                    let mut group = Group::with_capacity(GROUP_SIZE);
                    for _ in 0..GROUP_SIZE {
                        let Some(packet) = source.next_packet()? else {
                            break;
                        };
                        group.push_back((packet.bytes, packet.mask));
                    }
                    if group.is_empty() || send.send(group).is_err() {
                        return Ok(());
                    }
                }
            })?;
        let stats = Arc::new(Mutex::new(Stats::new(engine.rules.len())));
        let budget = Budget(Rc::new(Cell::new(0)));
        let source = Indexed {
            groups,
            current: Group::new(),
            budget: budget.clone(),
            stats: stats.clone(),
        };
        // Drop the receiver on any writer error before joining a producer
        // potentially blocked on a full queue. EOF also requires a clean join.
        let result = drain(engine, source, output, stats, budget);
        worker
            .join()
            .map_err(|_| io::Error::other("stream index worker failed"))??;
        result
    })
}

struct Prefetched<R> {
    first: Option<Packet>,
    rest: R,
}

impl<R: PacketRead> PacketRead for Prefetched<R> {
    fn next_packet(&mut self) -> io::Result<Option<Packet>> {
        if let Some(first) = self.first.take() {
            return Ok(Some(first));
        }
        self.rest.next_packet()
    }
}

fn drain(
    engine: &StreamingRedactor,
    mut source: impl PacketRead,
    mut output: impl Write,
    stats: Arc<Mutex<Stats>>,
    budget: Budget,
) -> io::Result<StreamCompletion> {
    let mut bytes_written = 0u64;
    let mut context = [0; CONTEXT];
    let mut context_len = 0;
    while let Some(packet) = source.next_packet()? {
        if packet.mask != 0 {
            // Later stages start at the same offset and with the same left
            // context. Their earlier input has already been proven unchanged.
            let source = Prefetched {
                first: Some(packet),
                rest: source,
            };
            let mut reader = pipeline(
                engine,
                source,
                stats.clone(),
                budget.clone(),
                &context[..context_len],
                usize::try_from(bytes_written)
                    .map_err(|_| invalid("stream input count overflow"))?,
            );
            while let Some(packet) = reader.next_packet()? {
                write_packet(&mut output, &packet, &mut bytes_written)?;
            }
            break;
        }
        let data = packet.data();
        context_len = data.len().min(CONTEXT);
        context[..context_len].copy_from_slice(&data[data.len() - context_len..]);
        write_packet(&mut output, &packet, &mut bytes_written)?;
    }
    output.flush()?;
    if budget.0.get() != 0 {
        return Err(io::Error::other("stream frame budget was not released"));
    }
    finish(&stats, bytes_written)
}

fn write_packet(
    output: &mut impl Write,
    packet: &Packet,
    bytes_written: &mut u64,
) -> io::Result<()> {
    output.write_all(packet.data())?;
    *bytes_written = bytes_written
        .checked_add(packet.data().len() as u64)
        .ok_or_else(|| invalid("stream output count overflow"))?;
    Ok(())
}

fn pipeline<'a>(
    engine: &StreamingRedactor,
    source: impl PacketRead + 'a,
    stats: Arc<Mutex<Stats>>,
    budget: Budget,
    context: &[u8],
    committed: usize,
) -> Box<dyn PacketRead + 'a> {
    let mut reader: Box<dyn PacketRead + 'a> = Box::new(source);
    for (index, rule) in engine.rules.iter().enumerate() {
        let mut filter = Filter::new(reader, rule, index, stats.clone(), budget.clone());
        filter.stage.buffer.extend_from_slice(context);
        filter.stage.context = context.len();
        filter.stage.base = committed - context.len();
        reader = Box::new(filter);
    }
    reader
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn frame_filters_resume_bypassing_after_several_separate_candidate_regions() {
        let engine =
            StreamingRedactor::with_patterns(&[("first", "FIRST"), ("second", "SECOND")]).unwrap();
        let stats = Arc::new(Mutex::new(Stats::new(2)));
        let budget = Budget(Rc::new(Cell::new(0)));
        let mut input = b"FIRST".to_vec();
        input.extend(vec![b' '; SOURCE_FRAME * 4]);
        input.extend_from_slice(b"SECOND");
        input.extend(vec![b' '; SOURCE_FRAME * 4]);
        input.extend_from_slice(b"FIRST");
        input.extend(vec![b' '; SOURCE_FRAME * 4]);
        let source = Source::new(&engine, input.as_slice(), stats.clone(), budget.clone());
        let mut reader = pipeline(&engine, source, stats.clone(), budget.clone(), &[], 0);
        let mut output = Vec::new();
        while let Some(packet) = reader.next_packet().unwrap() {
            output.extend_from_slice(packet.data());
        }
        drop(reader);
        assert_eq!(budget.0.get(), 0);
        let state = super::super::lock(&stats).unwrap();
        assert_eq!(state.stages[0].match_count(), 2);
        assert_eq!(state.stages[1].match_count(), 1);
        assert!(
            state.bypassed.iter().all(|&bytes| bytes > SOURCE_FRAME * 6),
            "each stage must resume bypassing, not just unrelated stages: {:?}",
            state.bypassed
        );
        assert!(output.starts_with(b"<REDACTED:first>"));
        assert!(!output.windows(6).any(|bytes| bytes == b"SECOND"));
    }

    #[test]
    fn evidence_compression_is_bounded_conservative_and_expires_when_consumed() {
        let last_mask = Rc::new(Cell::new(0));
        let mut evidence = Evidence {
            spans: VecDeque::new(),
            last_mask: last_mask.clone(),
            ready_mask: 0,
        };
        for index in 0..1000 {
            last_mask.set(1u64 << (index % 50));
            evidence.append(1).unwrap();
            assert!(evidence.spans.len() <= MAX_SPANS);
        }
        for index in 0..1000 {
            evidence.ready_mask = 0;
            evidence.consume(1).unwrap();
            assert_ne!(evidence.ready_mask & (1u64 << (index % 50)), 0);
        }
        assert_eq!(evidence.pending_mask(), 0);
        assert!(evidence.spans.is_empty());
    }

    #[test]
    fn frame_budget_refuses_overcommit_and_recovers_all_reservations_on_read_failure() {
        let budget = Budget(Rc::new(Cell::new(0)));
        let lease = budget.reserve(FRAME_BUDGET).unwrap();
        assert!(budget.reserve(1).is_err());
        drop(lease);
        assert_eq!(budget.0.get(), 0);
        struct Fails;
        impl Read for Fails {
            fn read(&mut self, _: &mut [u8]) -> io::Result<usize> {
                Err(io::Error::other("fixture read failure"))
            }
        }
        let engine = StreamingRedactor::with_patterns(&[("first", "FIRST")]).unwrap();
        let stats = Arc::new(Mutex::new(Stats::new(1)));
        let source = Source::new(&engine, Fails, stats.clone(), budget.clone());
        let mut reader = pipeline(&engine, source, stats, budget.clone(), &[], 0);
        assert!(reader.next_packet().is_err());
        drop(reader);
        assert_eq!(budget.0.get(), 0);
        assert!(budget.reserve(FRAME_BUDGET).is_ok());
    }
}
