// Package audit records workflow selection decisions and the aggregate counters
// derived from them.
//
// Audit output answers "who selected what, and why" for a single request. The
// counters answer "how often is each outcome happening" for a dashboard. Both
// live in one Recorder so that a decision and its counter must be written under
// the same lock: it is impossible to increment a counter without also producing
// a record, which is the property an investigator needs when the two disagree.
package audit

import (
	"errors"
	"fmt"
	"strings"
	"sync"
)

// Record is one auditable workflow decision.
//
// The struct is intentionally flat and free of pointers so that a record can be
// serialized, compared, and copied without aliasing concerns. Labels are the
// only map, and Recorder.Record copies them before the record becomes visible
// to a sink.
type Record struct {
	// Sequence is assigned by the recorder; a value supplied by the caller is
	// overwritten. It orders records within one recorder instance and is not
	// globally unique across processes.
	Sequence int64
	// WorkflowID is the identifier as presented by the caller, not normalized,
	// so that the audit trail reflects what the operator actually sent.
	WorkflowID string
	// Decision is either "allowed" or "rejected". Any other value is refused by
	// Recorder.Record, so a typo in a caller cannot silently create a new
	// dashboard series.
	Decision string
	// Reason is the stable rejection token from selection.RejectionError, or
	// "selected" for an allowed decision.
	Reason string
	// Actor identifies the caller for accountability.
	Actor string
	// Attempt is the discovery attempt the decision was based on, or zero when
	// the decision did not consult discovery.
	Attempt int
	// Labels are the positive selector labels in effect for the decision.
	Labels map[string]string
	// DurationMillis is how long the decision took. The recorder buckets it; it
	// does not store the raw value.
	DurationMillis int
}

// Sink receives finished records.
//
// Write is called while the recorder holds its own lock. Implementations must
// therefore be fast and must not call back into the Recorder; a sink that needs
// to do slow I/O should buffer internally and flush on its own schedule. A
// returned error is counted and surfaced to the caller but does not roll back
// the in-memory record, because losing the audit trail entirely is worse than
// losing the downstream copy.
type Sink interface {
	Write(record Record) error
}

// Recorder is a concurrency-safe audit log with bounded in-memory retention.
//
// Records accumulate in a ring of at most capacity entries; older entries are
// dropped and counted rather than growing without bound. The counter map is
// updated for every accepted record, including records that the ring has
// already evicted, so aggregate counts remain accurate even when the retained
// sample is truncated.
type Recorder struct {
	mu       sync.Mutex
	sequence int64
	sink     Sink
	capacity int
	buffer   []Record
	next     int
	dropped  int64
	counters map[string]int64
	failures int64
}

// NewRecorder builds a recorder over a sink.
//
// A nil sink selects the in-memory sink, which is the useful default for tests
// and for the administrative tools that only need counters. Capacity zero
// selects 64 retained records; a negative capacity is rejected rather than
// treated as unlimited, because an unbounded audit buffer is a memory leak that
// only shows up during the incident it was supposed to document.
func NewRecorder(sink Sink, capacity int) (*Recorder, error) {
	if capacity < 0 {
		return nil, fmt.Errorf("audit: capacity must not be negative, got %d", capacity)
	}
	resolved := capacity
	if resolved == 0 {
		resolved = 64
	}
	if sink == nil {
		sink = &memorySink{records: make([]Record, 0, resolved), capacity: resolved}
	}

	return &Recorder{
		sink:     sink,
		capacity: resolved,
		buffer:   make([]Record, 0, resolved),
		counters: make(map[string]int64, 8),
	}, nil
}

// Record validates, sequences, counts, and stores one decision.
//
// Ordering inside the lock is deliberate:
//
//  1. The decision token is validated before anything is mutated, so an invalid
//     call leaves the recorder exactly as it was.
//  2. The sequence number is assigned under the lock, which makes it a total
//     order over accepted records even when callers race.
//  3. Counters are updated before the sink call. If the sink fails, the record
//     still counts: the decision happened, and the counter describes decisions,
//     not successful writes.
//  4. The record is appended to the ring before the sink call for the same
//     reason, and because the ring is the authoritative in-process copy.
//
// Calling the sink while holding the lock serializes downstream writes. That is
// a deliberate trade: audit order must match sequence order, and a sink that
// reorders records would make the sequence field meaningless. Sinks that cannot
// tolerate serialization should queue internally.
func (r *Recorder) Record(record Record) error {
	if r == nil {
		return errors.New("audit: nil recorder")
	}
	if record.Decision != "allowed" && record.Decision != "rejected" {
		return fmt.Errorf("audit: unsupported decision %q", record.Decision)
	}
	if strings.TrimSpace(record.WorkflowID) == "" {
		return errors.New("audit: workflow id must not be empty")
	}

	r.mu.Lock()
	defer r.mu.Unlock()

	r.sequence++
	record.Sequence = r.sequence
	record.Reason = strings.TrimSpace(record.Reason)
	if record.Labels != nil {
		labels := make(map[string]string, len(record.Labels))
		for key, value := range record.Labels {
			labels[strings.ToLower(strings.TrimSpace(key))] = value
		}
		record.Labels = labels
	}

	r.counters["decision:"+record.Decision]++
	if record.Reason != "" {
		r.counters["reason:"+record.Reason]++
	}
	switch {
	case record.DurationMillis < 0:
		r.counters["latency:invalid"]++
	case record.DurationMillis <= 10:
		r.counters["latency:le_10ms"]++
	case record.DurationMillis <= 100:
		r.counters["latency:le_100ms"]++
	case record.DurationMillis <= 1000:
		r.counters["latency:le_1s"]++
	default:
		r.counters["latency:gt_1s"]++
	}

	if len(r.buffer) < r.capacity {
		r.buffer = append(r.buffer, record)
	} else {
		r.buffer[r.next] = record
		r.next = (r.next + 1) % r.capacity
		r.dropped++
	}

	if err := r.sink.Write(record); err != nil {
		r.failures++
		return fmt.Errorf("audit: sink write failed for sequence %d: %w", record.Sequence, err)
	}
	return nil
}

// Validate checks that the recorder is usable.
//
// This is a configuration check: it verifies that a sink is attached and that
// the retention capacity is sane. It does NOT validate workflow identifiers,
// catalog membership, or discovery membership; those checks belong to
// selection.Validator.Validate, which has the catalog and discovery state
// needed to perform them. The shared method name is a deliberate hazard for
// callers that reach for the nearest Validate without checking the receiver.
func (r *Recorder) Validate() error {
	if r == nil {
		return errors.New("audit: recorder is nil")
	}
	r.mu.Lock()
	defer r.mu.Unlock()

	if r.sink == nil {
		return errors.New("audit: recorder has no sink")
	}
	if r.capacity <= 0 {
		return fmt.Errorf("audit: invalid capacity %d", r.capacity)
	}
	if r.buffer == nil {
		return errors.New("audit: recorder buffer is not initialized")
	}
	return nil
}

// Counters returns a snapshot of the aggregate counters.
//
// Keys use a "family:value" convention:
//
//	decision:allowed, decision:rejected
//	reason:undiscovered_workflow, reason:selected, ...
//	latency:le_10ms, latency:le_100ms, latency:le_1s, latency:gt_1s
//
// The snapshot is a copy, so a caller may render or diff it without holding the
// recorder lock. The dropped and sink-failure counters are included as
// retention:dropped and sink:failures respectively.
func (r *Recorder) Counters() map[string]int64 {
	if r == nil {
		return nil
	}
	r.mu.Lock()
	defer r.mu.Unlock()

	snapshot := make(map[string]int64, len(r.counters)+2)
	for key, value := range r.counters {
		snapshot[key] = value
	}
	snapshot["retention:dropped"] = r.dropped
	snapshot["sink:failures"] = r.failures
	return snapshot
}

// latencyBucket boundaries are coarse on purpose: this recorder answers "is
// selection fast or slow", not "what is p99". They are applied inline in Record
// so that the bucket set stays visible next to the counter keys it produces.

// memorySink retains records it receives. NewRecorder gives the default sink
// the recorder's capacity so the default path is bounded too; an explicitly
// constructed memorySink with capacity zero retains everything for tools that
// want a full batch.
type memorySink struct {
	mu       sync.Mutex
	records  []Record
	capacity int
}

// Write appends the record.
//
// No label copy is needed here: Recorder.Record already replaced the caller's
// map with its own copy before calling the sink, and the stored value is a copy
// of the record struct. The sink's own lock protects concurrent appends from
// multiple recorders that share one sink.
func (m *memorySink) Write(record Record) error {
	if m == nil {
		return errors.New("audit: nil memory sink")
	}

	m.mu.Lock()
	defer m.mu.Unlock()
	if m.capacity > 0 && len(m.records) >= m.capacity {
		copy(m.records, m.records[1:])
		m.records[len(m.records)-1] = record
		return nil
	}
	m.records = append(m.records, record)
	return nil
}
