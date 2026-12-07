//! The outstation's application layer: what it answers to each request,
//! when it sends unsolicited responses, and which events a confirmation
//! deletes. Fragments in, fragments out, and the time passed in.
//!
//! What it supports:
//!
//! - READ of class 0 (every current value), of classes 1, 2 and 3 with or
//!   without a count limit, and of a kind's current values whole or by a
//!   range of indexes. An integrity poll, classes 1, 2, 3 and 0 in one
//!   request, gets the waiting events and then every current value.
//! - WRITE of IIN1.7 to 0 (group 80 variation 1, index 7), which clears
//!   the restart indication. Nothing else can be written.
//! - ENABLE and DISABLE UNSOLICITED for classes 1, 2 and 3.
//! - CONFIRM of a solicited or unsolicited response.
//! - Anything else gets a response with IIN2.0 and nothing in it.
//!
//! Every response is one fragment. Current values always fit, which
//! [`Outstation::new`] checks when it's compiled; events fill what room is
//! left, and the class bits of IIN1 tell the master when more are waiting,
//! so it reads again.
//!
//! The events of one record go out in one response or not at all, so a
//! confirmation releases whole records. Within a class, events go out
//! oldest first: when a record doesn't fit, or its events are out in an
//! unsolicited response still waiting for its confirmation (or the other
//! way round), nothing after it in its class goes in that response.
//!
//! A request with the sequence number and octets of the last one gets the
//! last response again without being acted on again, while that response
//! is still waiting for its confirmation, or if it asked for none.

use crate::app::{
    self, Control, Iin, ObjectHeader, ParseError, RESPONSE_HEADER, Range, Request, Writer,
    function, qualifier,
};
use crate::events::{self, Event, Mark};
use crate::points::{Class, Kind, Point, Value};
use crate::transport::MAX_FRAGMENT;

/// How the outstation sends unsolicited responses.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Unsolicited {
    /// For each class, how many waiting events trigger a response. At
    /// least 1.
    pub count: [u16; 3],
    /// For each class, how long its oldest waiting event waits before it
    /// triggers a response whatever the count.
    pub hold_ms: [u64; 3],
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub struct Config {
    /// How long a response that asked for a confirmation waits for it. A
    /// solicited response's events then wait for the next poll; an
    /// unsolicited response is sent again.
    pub confirm_timeout_ms: u64,
    /// None if the outstation never sends unsolicited responses, in which
    /// case it answers ENABLE and DISABLE UNSOLICITED with IIN2.0.
    pub unsolicited: Option<Unsolicited>,
}

/// One change to a point, as part of a record.
#[derive(Clone, Copy, Debug, PartialEq)]
pub struct Update {
    pub index: u16,
    pub value: Value,
    pub flags: u8,
    /// The class of the event the change makes, or None for a change to
    /// the current value with no event.
    pub class: Option<Class>,
}

/// Why a record was refused. Nothing of it was taken.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum PushError {
    /// The events don't fit in the buffer now. Offer the record again once
    /// confirmations have made room.
    Full,
    /// No point of that kind at that index.
    Index { kind: Kind, index: u16 },
    /// A record's events must all be of one class, so that one class's
    /// read releases it whole.
    MixedClasses,
    /// A record numbered below the last one pushed.
    Order { record: u64, next: u64 },
    /// More events than the buffer could ever hold.
    TooBig,
}

const MAX_HEADERS: usize = 16;

/// The solicited response waiting for its confirmation.
#[derive(Clone, Copy, Debug)]
struct Wait {
    seq: u8,
    deadline: u64,
    /// The overflow generation the response reported, if it set IIN2.3.
    overflow: Option<u32>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum UnsolState {
    /// The null response with the restart indication is due at this time.
    Startup { at: u64 },
    /// A response is out, waiting for a confirmation until the deadline;
    /// `null` if it's the startup's null response.
    Waiting { null: bool, deadline: u64 },
    /// Free to send when events trigger and the master has enabled their
    /// class.
    Idle,
}

#[derive(Clone, Copy, Debug)]
enum ReadItem {
    Class0,
    Static { kind: Kind, start: u16, stop: u16 },
}

/// A DNP3 outstation's application layer with `B` binary inputs, `A`
/// analog inputs, `C` counters and room for `E` events.
pub struct Outstation<const B: usize, const A: usize, const C: usize, const E: usize> {
    config: Config,
    binary: [Point; B],
    analog: [Point; A],
    counter: [Point; C],
    /// The time of the newest record that set current values: an older
    /// record (a replay) adds its events but leaves them alone.
    current_ms: Option<u64>,
    events: events::Buffer<E>,

    restart: bool,
    broadcast: bool,
    overflow: bool,
    /// Counts overflows, so a confirmation clears IIN2.3 only if no new
    /// overflow came after the response that reported it.
    overflow_gen: u32,
    /// Classes enabled for unsolicited responses.
    enabled: [bool; 3],

    request: [u8; MAX_FRAGMENT],
    request_len: usize,
    /// The sequence number of the last request answered, and whether its
    /// response asked for a confirmation.
    last: Option<(u8, bool)>,
    response: [u8; MAX_FRAGMENT],
    response_len: usize,
    wait: Option<Wait>,

    unsol: Option<UnsolState>,
    unsol_seq: u8,
    unsol_tx: [u8; MAX_FRAGMENT],
    unsol_len: usize,
    unsol_overflow: Option<u32>,
}

impl<const B: usize, const A: usize, const C: usize, const E: usize> Outstation<B, A, C, E> {
    /// Class 0's octets: each kind's header with a two-octet range and its
    /// values.
    const CLASS0: usize = static_size(B, 1) + static_size(A, 5) + static_size(C, 5);

    /// An outstation that has just started: every point zero, with the
    /// RESTART flag and not ONLINE, IIN1.7 set, unsolicited responses
    /// disabled, and if it sends them, the null response due now.
    pub fn new(config: Config, now_ms: u64) -> Self {
        const {
            assert!(
                Self::CLASS0 <= MAX_FRAGMENT - RESPONSE_HEADER,
                "every current value must fit in one response"
            );
            assert!(B <= 65536 && A <= 65536 && C <= 65536);
            assert!(E > 0);
        }
        if let Some(u) = config.unsolicited {
            assert!(u.count.iter().all(|&c| c > 0), "a trigger count of 0");
        }
        Self {
            config,
            binary: [Point::initial(Kind::Binary); B],
            analog: [Point::initial(Kind::Analog); A],
            counter: [Point::initial(Kind::Counter); C],
            current_ms: None,
            events: events::Buffer::new(),
            restart: true,
            broadcast: false,
            overflow: false,
            overflow_gen: 0,
            enabled: [false; 3],
            request: [0; MAX_FRAGMENT],
            request_len: 0,
            last: None,
            response: [0; MAX_FRAGMENT],
            response_len: 0,
            wait: None,
            unsol: config
                .unsolicited
                .map(|_| UnsolState::Startup { at: now_ms }),
            unsol_seq: 0,
            unsol_tx: [0; MAX_FRAGMENT],
            unsol_len: 0,
            unsol_overflow: None,
        }
    }

    fn points(&self, kind: Kind) -> &[Point] {
        match kind {
            Kind::Binary => &self.binary,
            Kind::Analog => &self.analog,
            Kind::Counter => &self.counter,
        }
    }

    fn points_mut(&mut self, kind: Kind) -> &mut [Point] {
        match kind {
            Kind::Binary => &mut self.binary,
            Kind::Analog => &mut self.analog,
            Kind::Counter => &mut self.counter,
        }
    }

    /// A point's current value.
    pub fn point(&self, kind: Kind, index: u16) -> Option<Point> {
        self.points(kind).get(usize::from(index)).copied()
    }

    /// The events in the buffer, oldest first.
    pub fn events(&self) -> impl Iterator<Item = &Event> {
        self.events.iter()
    }

    /// How many more events the buffer takes now.
    pub fn room(&self) -> usize {
        self.events.room()
    }

    /// Every record numbered below this has had all its events confirmed
    /// by the master.
    pub fn released_below(&self) -> u64 {
        self.events.released_below()
    }

    /// Whether the master has cleared the restart indication.
    pub fn restart_cleared(&self) -> bool {
        !self.restart
    }

    /// Whether a class is enabled for unsolicited responses.
    pub fn unsolicited_enabled(&self, class: Class) -> bool {
        self.enabled[class.index()]
    }

    /// Sets IIN2.3: events were lost before they reached the outstation,
    /// for the owner to call when its own store refused a record. The
    /// buffer itself never loses one. The master's confirmation of a
    /// response that reported it clears it.
    pub fn mark_overflow(&mut self) {
        self.overflow = true;
        self.overflow_gen = self.overflow_gen.wrapping_add(1);
    }

    /// Takes a record's changes, all or none, at `now_ms` on the
    /// outstation's clock. `time_ms` is when the values were taken, and
    /// goes out with each event. A record number, if given, must not be
    /// below the last one; [`Outstation::released_below`] counts them.
    pub fn push_record(
        &mut self,
        now_ms: u64,
        record: Option<u64>,
        time_ms: u64,
        updates: &[Update],
    ) -> Result<(), PushError> {
        let mut class = None;
        let mut count = 0;
        for u in updates {
            let kind = u.value.kind();
            if usize::from(u.index) >= self.points(kind).len() {
                return Err(PushError::Index {
                    kind,
                    index: u.index,
                });
            }
            if let Some(c) = u.class {
                if record.is_some() && class.is_some_and(|k| k != c) {
                    return Err(PushError::MixedClasses);
                }
                class = Some(c);
                count += 1;
            }
        }
        if let Some(record) = record {
            let next = self.events.next_record();
            if record < next {
                return Err(PushError::Order { record, next });
            }
        }
        if count > E {
            return Err(PushError::TooBig);
        }
        if count > self.events.room() {
            return Err(PushError::Full);
        }
        if self.current_ms.is_none_or(|t| time_ms >= t) {
            self.current_ms = Some(time_ms);
            for u in updates {
                let point = &mut self.points_mut(u.value.kind())[usize::from(u.index)];
                *point = Point {
                    value: u.value,
                    flags: u.flags,
                };
            }
        }
        self.events.push(updates.iter().filter_map(|u| {
            Some(Event {
                index: u.index,
                point: Point {
                    value: u.value,
                    flags: u.flags,
                },
                class: u.class?,
                time_ms,
                queued_ms: now_ms,
                record,
                mark: Mark::Free,
            })
        }));
        Ok(())
    }

    /// The IIN common to every response, before the bits a request adds.
    fn iin(&self) -> Iin {
        let mut iin = Iin::default();
        if self.restart {
            iin |= Iin::RESTART;
        }
        if self.overflow {
            iin |= Iin::EVENT_BUFFER_OVERFLOW;
        }
        for (class, bit) in [
            (Class::One, Iin::CLASS_1),
            (Class::Two, Iin::CLASS_2),
            (Class::Three, Iin::CLASS_3),
        ] {
            if self.events.waiting(class) {
                iin |= bit;
            }
        }
        iin
    }

    /// Takes a fragment from the master. Returns the response to send, if
    /// any. `broadcast` says the fragment came to a broadcast address: it's
    /// acted on but not answered, and the next response sets IIN1.0.
    pub fn on_fragment(&mut self, fragment: &[u8], broadcast: bool, now_ms: u64) -> Option<&[u8]> {
        let request = Request::parse(fragment)?;
        let c = request.control;
        if !c.fir || !c.fin {
            return None;
        }
        if request.function == function::CONFIRM {
            if !broadcast {
                self.on_confirm(c);
            }
            return None;
        }
        if c.uns {
            return None;
        }
        if broadcast {
            self.broadcast = true;
            if request.function != function::READ {
                let mut scratch = [0u8; RESPONSE_HEADER];
                let mut w = Writer::response(&mut scratch, c, function::RESPONSE);
                self.act(request, &mut w);
            }
            return None;
        }
        let repeat = self.last.is_some_and(|(seq, con)| {
            seq == c.seq
                && (!con || self.wait.is_some())
                && self.request[..self.request_len] == *fragment
        });
        if repeat {
            return Some(&self.response[..self.response_len]);
        }
        // A new request ends the wait for the last response's confirmation.
        if self.wait.take().is_some() {
            self.events.unmark(Mark::Solicited);
        }
        let response_control = Control {
            fir: true,
            fin: true,
            con: false,
            uns: false,
            seq: c.seq,
        };
        let mut buf = [0u8; MAX_FRAGMENT];
        let mut w = Writer::response(&mut buf, response_control, function::RESPONSE);
        let mut iin = self.act(request, &mut w);
        let carries_events = self.events.iter().any(|e| e.mark == Mark::Solicited);
        iin |= self.iin();
        if self.broadcast {
            iin |= Iin::BROADCAST;
            self.broadcast = false;
        }
        w.set_iin(iin);
        if carries_events {
            w.set_control(Control {
                con: true,
                ..response_control
            });
            self.wait = Some(Wait {
                seq: c.seq,
                deadline: now_ms.saturating_add(self.config.confirm_timeout_ms),
                overflow: iin
                    .contains(Iin::EVENT_BUFFER_OVERFLOW)
                    .then_some(self.overflow_gen),
            });
        }
        let n = w.finish();
        self.response[..n].copy_from_slice(&buf[..n]);
        self.response_len = n;
        self.request[..fragment.len()].copy_from_slice(fragment);
        self.request_len = fragment.len();
        self.last = Some((c.seq, carries_events));
        Some(&self.response[..n])
    }

    fn on_confirm(&mut self, c: Control) {
        if c.uns {
            let Some(UnsolState::Waiting { .. }) = self.unsol else {
                return;
            };
            if c.seq != self.unsol_seq {
                return;
            }
            self.events.remove(Mark::Unsolicited);
            let reported = self.unsol_overflow.take();
            self.clear_overflow(reported);
            self.unsol = Some(UnsolState::Idle);
            self.unsol_seq = (self.unsol_seq + 1) & 0x0F;
        } else {
            let Some(wait) = self.wait else {
                return;
            };
            if c.seq != wait.seq {
                return;
            }
            self.wait = None;
            self.events.remove(Mark::Solicited);
            self.clear_overflow(wait.overflow);
        }
    }

    fn clear_overflow(&mut self, reported: Option<u32>) {
        if reported == Some(self.overflow_gen) {
            self.overflow = false;
        }
    }

    /// Acts on a request and writes its objects. Returns the IIN bits the
    /// request itself sets.
    fn act(&mut self, request: Request<'_>, w: &mut Writer<'_>) -> Iin {
        match request.function {
            function::READ => self.read(request.objects, w),
            function::WRITE => self.write(request.objects),
            function::ENABLE_UNSOLICITED => self.set_unsolicited(request.objects, true),
            function::DISABLE_UNSOLICITED => self.set_unsolicited(request.objects, false),
            _ => Iin::NO_FUNCTION,
        }
    }

    fn read(&mut self, mut objects: app::Objects<'_>, w: &mut Writer<'_>) -> Iin {
        let mut items = [ReadItem::Class0; MAX_HEADERS];
        let mut n_items = 0;
        let mut limits: [Option<Limit>; 3] = [None; 3];
        while let Some(header) = objects.next_header() {
            let header = match header {
                Ok(h) => h,
                Err(e) => return parse_error(e),
            };
            if n_items == MAX_HEADERS {
                return Iin::PARAMETER_ERROR;
            }
            match self.read_item(header) {
                Ok(Some(item)) => {
                    items[n_items] = item;
                    n_items += 1;
                }
                Ok(None) => {
                    let class = Class::from_variation(header.variation)
                        .expect("read_item gives None only for classes 1 to 3");
                    let limit = match header.range {
                        Range::Count(n) => Limit::Count(n),
                        _ => Limit::All,
                    };
                    let slot = &mut limits[class.index()];
                    *slot = Some(slot.map_or(limit, |l| l.merge(limit)));
                }
                Err(iin) => return iin,
            }
        }
        let items = &items[..n_items];
        let static_octets: usize = items.iter().map(|i| self.item_size(*i)).sum();
        if static_octets > w.room() {
            return Iin::PARAMETER_ERROR;
        }
        w.reserve(static_octets);
        self.write_events(w, limits, Mark::Solicited);
        w.release();
        for item in items {
            match *item {
                ReadItem::Class0 => {
                    for kind in [Kind::Binary, Kind::Counter, Kind::Analog] {
                        let len = self.points(kind).len();
                        if len > 0 {
                            self.write_static(w, kind, 0, (len - 1) as u16);
                        }
                    }
                }
                ReadItem::Static { kind, start, stop } => self.write_static(w, kind, start, stop),
            }
        }
        Iin::default()
    }

    /// What one header of a read asks for: Some for current values, None for
    /// events of a class (which go in the limits), or the IIN of an error.
    fn read_item(&self, h: ObjectHeader) -> Result<Option<ReadItem>, Iin> {
        if h.group == 60 {
            return match (h.variation, h.range) {
                (1, Range::All) => Ok(Some(ReadItem::Class0)),
                (1, _) => Err(Iin::PARAMETER_ERROR),
                (2..=4, Range::All | Range::Count(_)) => Ok(None),
                (2..=4, _) => Err(Iin::PARAMETER_ERROR),
                _ => Err(Iin::OBJECT_UNKNOWN),
            };
        }
        let Some(kind) = Kind::from_static_group(h.group) else {
            return Err(Iin::OBJECT_UNKNOWN);
        };
        if h.variation != 0 && h.variation != kind.static_object().1 {
            return Err(Iin::OBJECT_UNKNOWN);
        }
        let len = self.points(kind).len();
        match h.range {
            // No points of the kind: an empty range, which writes nothing.
            Range::All if len == 0 => Ok(Some(ReadItem::Static {
                kind,
                start: 1,
                stop: 0,
            })),
            Range::All => Ok(Some(ReadItem::Static {
                kind,
                start: 0,
                stop: (len - 1) as u16,
            })),
            Range::StartStop { start, stop } if usize::from(stop) < len => {
                Ok(Some(ReadItem::Static { kind, start, stop }))
            }
            _ => Err(Iin::PARAMETER_ERROR),
        }
    }

    fn item_size(&self, item: ReadItem) -> usize {
        match item {
            ReadItem::Class0 => Self::CLASS0,
            ReadItem::Static { kind, start, stop } if start <= stop => {
                range_header(stop) + (usize::from(stop - start) + 1) * kind.static_size()
            }
            ReadItem::Static { .. } => 0,
        }
    }

    fn write_static(&self, w: &mut Writer<'_>, kind: Kind, start: u16, stop: u16) {
        if start > stop {
            return;
        }
        let (group, variation) = kind.static_object();
        let ok = if stop <= 0xFF {
            w.put(&[
                group,
                variation,
                qualifier::START_STOP_8,
                start as u8,
                stop as u8,
            ])
        } else {
            let [s0, s1] = start.to_le_bytes();
            let [e0, e1] = stop.to_le_bytes();
            w.put(&[group, variation, qualifier::START_STOP_16, s0, s1, e0, e1])
        };
        debug_assert!(ok, "room for current values was reserved");
        let mut value = [0u8; 5];
        for point in &self.points(kind)[usize::from(start)..=usize::from(stop)] {
            let n = point.write_static(&mut value);
            let ok = w.put(&value[..n]);
            debug_assert!(ok, "room for current values was reserved");
        }
    }

    /// Writes waiting events of the classes in `limits` into `w`, oldest
    /// first, whole records only, and marks them `mark`.
    fn write_events(&mut self, w: &mut Writer<'_>, mut limits: [Option<Limit>; 3], mark: Mark) {
        // The object header being added to: its group and variation, where
        // its count sits and the count so far.
        let mut run: Option<((u8, u8), usize, u16)> = None;
        let mut i = 0;
        while let Some(first) = self.events.get(i).copied() {
            // The group: this event and the rest of its record after it.
            let mut end = i + 1;
            while self.events.get(end).is_some_and(|e| first.same_group(e)) {
                end += 1;
            }
            let group_len = end - i;
            let class = first.class.index();
            let wanted =
                first.mark == Mark::Free && limits[class].is_some_and(|l| l.allows(group_len));
            if wanted {
                let mark_len = w.len();
                let mark_run = run;
                let mut fits = true;
                for j in i..end {
                    let event = *self.events.get(j).expect("in the group");
                    if !put_event(w, &mut run, &event) {
                        fits = false;
                        break;
                    }
                }
                if fits {
                    for j in i..end {
                        self.events.get_mut(j).expect("in the group").mark = mark;
                    }
                    limits[class] = limits[class].map(|l| l.take(group_len));
                } else {
                    w.truncate(mark_len);
                    run = mark_run;
                    if let Some((_, at, count)) = run {
                        w.patch_u16(at, count);
                    }
                    // Oldest first within a class: nothing after this record.
                    limits[class] = None;
                }
            } else if limits[class].is_some() {
                // Over the count limit, or out in the other kind of response
                // and not yet confirmed: the class stops here, so it still
                // reaches the master oldest first.
                limits[class] = None;
            }
            i = end;
        }
    }

    fn write(&mut self, mut objects: app::Objects<'_>) -> Iin {
        let mut clear_restart = false;
        while let Some(header) = objects.next_header() {
            let header = match header {
                Ok(h) => h,
                Err(e) => return parse_error(e),
            };
            if (header.group, header.variation) != (80, 1) {
                return Iin::OBJECT_UNKNOWN;
            }
            let Range::StartStop { start, stop } = header.range else {
                return Iin::PARAMETER_ERROR;
            };
            let count = usize::from(stop - start) + 1;
            let Ok(bits) = objects.take(count.div_ceil(8)) else {
                return Iin::PARAMETER_ERROR;
            };
            // Only IIN1.7 may be written, and only to 0.
            if (start, stop) != (7, 7) || bits[0] & 0x01 != 0 {
                return Iin::PARAMETER_ERROR;
            }
            clear_restart = true;
        }
        if clear_restart {
            self.restart = false;
        }
        Iin::default()
    }

    fn set_unsolicited(&mut self, mut objects: app::Objects<'_>, on: bool) -> Iin {
        if self.unsol.is_none() {
            return Iin::NO_FUNCTION;
        }
        let mut classes = [false; 3];
        while let Some(header) = objects.next_header() {
            let header = match header {
                Ok(h) => h,
                Err(e) => return parse_error(e),
            };
            if header.group != 60 {
                return Iin::OBJECT_UNKNOWN;
            }
            let Some(class) = Class::from_variation(header.variation) else {
                return if header.variation == 1 {
                    Iin::PARAMETER_ERROR
                } else {
                    Iin::OBJECT_UNKNOWN
                };
            };
            if header.range != Range::All {
                return Iin::PARAMETER_ERROR;
            }
            classes[class.index()] = true;
        }
        for (enabled, named) in self.enabled.iter_mut().zip(classes) {
            if named {
                *enabled = on;
            }
        }
        Iin::default()
    }

    /// Moves the timers on to `now_ms`: a solicited response's confirmation
    /// timing out, and the unsolicited responses. Returns an unsolicited
    /// response to send, if one is due.
    pub fn poll(&mut self, now_ms: u64) -> Option<&[u8]> {
        if let Some(wait) = self.wait
            && now_ms >= wait.deadline
        {
            self.wait = None;
            self.events.unmark(Mark::Solicited);
        }
        let config = self.config.unsolicited?;
        match self.unsol? {
            UnsolState::Startup { at } if now_ms >= at => {
                self.build_unsolicited(false);
                self.unsol = Some(UnsolState::Waiting {
                    null: true,
                    deadline: now_ms.saturating_add(self.config.confirm_timeout_ms),
                });
                Some(&self.unsol_tx[..self.unsol_len])
            }
            UnsolState::Waiting { null, deadline } if now_ms >= deadline => {
                // No confirmation: the same response again, same sequence
                // number, until the master answers.
                self.unsol = Some(UnsolState::Waiting {
                    null,
                    deadline: now_ms.saturating_add(self.config.confirm_timeout_ms),
                });
                Some(&self.unsol_tx[..self.unsol_len])
            }
            UnsolState::Idle if self.wait.is_none() && self.triggered(&config, now_ms) => {
                self.build_unsolicited(true);
                if !self.events.iter().any(|e| e.mark == Mark::Unsolicited) {
                    // Nothing fit (a record bigger than a fragment would be
                    // refused at push, so this is only a race with a read).
                    return None;
                }
                self.unsol = Some(UnsolState::Waiting {
                    null: false,
                    deadline: now_ms.saturating_add(self.config.confirm_timeout_ms),
                });
                Some(&self.unsol_tx[..self.unsol_len])
            }
            _ => None,
        }
    }

    fn triggered(&self, config: &Unsolicited, now_ms: u64) -> bool {
        Class::ALL.iter().any(|&class| {
            let i = class.index();
            if !self.enabled[i] {
                return false;
            }
            let (count, oldest) = self.events.waiting_count(class);
            count >= usize::from(config.count[i])
                || oldest.is_some_and(|t| now_ms.saturating_sub(t) >= config.hold_ms[i])
        })
    }

    /// When [`Outstation::poll`] next has something to do, if ever.
    pub fn next_deadline(&self) -> Option<u64> {
        let mut next = self.wait.map(|w| w.deadline);
        let mut sooner = |t: u64| next = Some(next.map_or(t, |n: u64| n.min(t)));
        match self.unsol {
            Some(UnsolState::Startup { at }) => sooner(at),
            Some(UnsolState::Waiting { deadline, .. }) => sooner(deadline),
            Some(UnsolState::Idle) => {
                let config = self.config.unsolicited.expect("unsolicited is on");
                for class in Class::ALL {
                    let i = class.index();
                    if self.enabled[i]
                        && let (_, Some(oldest)) = self.events.waiting_count(class)
                    {
                        sooner(oldest.saturating_add(config.hold_ms[i]));
                    }
                }
            }
            None => {}
        }
        next
    }

    fn build_unsolicited(&mut self, with_events: bool) {
        let control = Control {
            fir: true,
            fin: true,
            con: true,
            uns: true,
            seq: self.unsol_seq,
        };
        let mut buf = [0u8; MAX_FRAGMENT];
        let mut w = Writer::response(&mut buf, control, function::UNSOLICITED_RESPONSE);
        if with_events {
            let limits = core::array::from_fn(|i| self.enabled[i].then_some(Limit::All));
            self.write_events(&mut w, limits, Mark::Unsolicited);
        }
        let iin = self.iin();
        w.set_iin(iin);
        self.unsol_overflow = iin
            .contains(Iin::EVENT_BUFFER_OVERFLOW)
            .then_some(self.overflow_gen);
        let n = w.finish();
        self.unsol_tx[..n].copy_from_slice(&buf[..n]);
        self.unsol_len = n;
    }
}

/// How many events of a class a read still takes.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum Limit {
    All,
    Count(u16),
}

impl Limit {
    fn merge(self, other: Limit) -> Limit {
        match (self, other) {
            (Limit::Count(a), Limit::Count(b)) => Limit::Count(a.saturating_add(b)),
            _ => Limit::All,
        }
    }

    fn allows(self, n: usize) -> bool {
        match self {
            Limit::All => true,
            Limit::Count(c) => n <= usize::from(c),
        }
    }

    fn take(self, n: usize) -> Limit {
        match self {
            Limit::All => Limit::All,
            Limit::Count(c) => Limit::Count(c - n as u16),
        }
    }
}

fn parse_error(e: ParseError) -> Iin {
    match e {
        ParseError::TooShort | ParseError::Qualifier(_) | ParseError::Range { .. } => {
            Iin::PARAMETER_ERROR
        }
    }
}

/// A range header's octets for a range ending at `stop`.
const fn range_header(stop: u16) -> usize {
    if stop <= 0xFF { 5 } else { 7 }
}

/// The octets of one kind's current values: header and values.
const fn static_size(n: usize, size: usize) -> usize {
    if n == 0 {
        0
    } else {
        range_header((n - 1) as u16) + n * size
    }
}

/// Writes one event, starting a new object header when its group and
/// variation differ from the run's, so events keep their order across
/// kinds. Returns false, leaving `run` as it was, if it doesn't fit.
fn put_event(w: &mut Writer<'_>, run: &mut Option<((u8, u8), usize, u16)>, event: &Event) -> bool {
    let kind = event.point.value.kind();
    let object = kind.event_object();
    let mut octets = [0u8; 2 + 11];
    octets[..2].copy_from_slice(&event.index.to_le_bytes());
    let mut body = [0u8; 11];
    let n = event.point.write_event(event.time_ms, &mut body);
    octets[2..2 + n].copy_from_slice(&body[..n]);
    let octets = &octets[..2 + n];
    match run {
        Some((o, at, count)) if *o == object && *count < u16::MAX => {
            if !w.put(octets) {
                return false;
            }
            *count += 1;
            let (at, count) = (*at, *count);
            w.patch_u16(at, count);
            true
        }
        _ => {
            let start = w.len();
            if !w.put(&[object.0, object.1, qualifier::INDEX_16_COUNT_16, 1, 0]) || !w.put(octets) {
                w.truncate(start);
                return false;
            }
            *run = Some((object, start + 3, 1));
            true
        }
    }
}

#[cfg(test)]
mod tests;
