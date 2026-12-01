// Package discovery holds the mutable, request-scoped side of workflow
// discovery: the attempt ledger, the label filters derived from a signal, and
// the client that talks to the upstream workflow service.
//
// State is deliberately separate from the client. A client is cheap to build
// per call, while State lives for the whole discovery flow so that later
// selection decisions can ask "was this workflow actually returned by the
// upstream service, in any attempt, including attempts that ultimately failed?".
//
// # Concurrency and memory
//
// One mutex guards three related structures: the attempt map, the discovered
// set, and the first-seen order slice. They are guarded together because every
// mutation that adds to one of them adds to at least one other, and splitting
// them into separate locks would create windows where Contains reports true
// before Discovered lists the identifier. The critical sections are short and
// never call out of the package, so a single mutex is simpler than a sharded
// design and cannot deadlock against itself.
//
// Atomic counters were considered and rejected for the same reason: the
// invariant is relational (set membership implies an order entry), and atomics
// can only protect one word at a time. The read path uses RWMutex because reads
// (Contains, Attempt, Discovered) outnumber writes in the selection phase, where
// every candidate is checked against the discovered set.
//
// Returned values are copies, never aliases. Attempt copies its label map and
// result slice; Discovered copies its order slice. A caller may therefore hold
// the result across calls without racing the discovery client, at the cost of
// one allocation per read. The copy is the contract: neither returned value can
// be used to mutate the ledger.
package discovery

import (
	"errors"
	"fmt"
	"sync"

	"synthetic/go-multichunk-workflow/internal/catalog"
)

// ErrUnknownAttempt is returned when a caller refers to an attempt number that
// this state never issued. It usually means the caller mixed up two State
// values, for example by rebuilding the client between attempts.
var ErrUnknownAttempt = errors.New("discovery: unknown attempt")

// Attempt is the immutable-after-completion record of one upstream call.
//
// Returned holds the identifiers the upstream service reported during this
// attempt. It is populated incrementally: RecordReturned may be called more
// than once for the same attempt when the client pages through a large result
// set, and it is also called for a partial page that arrives together with an
// error. That partial data is intentionally kept, because a workflow the
// upstream service named once has been observed even if the page as a whole
// failed.
type Attempt struct {
	// Number is the monotonically increasing attempt identifier, starting at 1.
	Number int
	// Labels are the positive match labels the attempt was issued with. They are
	// copied on entry so that later mutation of the caller's signal cannot
	// rewrite history.
	Labels map[string]string
	// Returned is the deduplicated list of workflow identifiers reported during
	// this attempt, in first-seen order.
	Returned []string
	// Completed reports whether the attempt reached a terminal state.
	Completed bool
	// Failure is the rendered error for a failed attempt, empty on success.
	Failure string
}

// State is the concurrency-safe ledger for one discovery flow.
//
// Every exported method takes the lock. Readers (Contains, Attempt,
// Discovered) take the read lock; mutators (BeginAttempt, RecordReturned,
// CompleteAttempt) take the write lock. No method calls another exported method
// while holding the lock, which keeps the lock ordering trivially acyclic.
type State struct {
	mu         sync.RWMutex
	next       int
	attempts   map[int]*Attempt
	discovered map[string]struct{}
	order      []string
}

// NewState returns an empty ledger ready for its first attempt.
//
// The zero value is not usable because the maps must be allocated; constructing
// through this function also documents the intent that a State is per-flow and
// must not be shared between unrelated discovery calls.
func NewState() *State {
	return &State{
		attempts:   make(map[int]*Attempt),
		discovered: make(map[string]struct{}),
	}
}

// BeginAttempt allocates the next attempt number and records the labels used.
//
// Attempt numbers are never reused, including after a failure, so an audit
// record that cites attempt 3 always refers to the third call and not to a
// retried version of the second. Starting a new attempt does not clear any
// previously discovered identifiers: that is the core state-preservation
// guarantee of the retry loop, and clearing here would silently discard
// evidence collected by an earlier partial response.
func (s *State) BeginAttempt(labels map[string]string) int {
	s.mu.Lock()
	defer s.mu.Unlock()

	s.next++
	number := s.next

	copied := make(map[string]string, len(labels))
	for key, value := range labels {
		copied[catalog.Normalize(key)] = value
	}

	s.attempts[number] = &Attempt{
		Number:   number,
		Labels:   copied,
		Returned: []string{},
	}
	return number
}

// RecordReturned merges identifiers into the attempt and into the flow-wide
// discovered set.
//
// Identifiers are normalized before deduplication, so "Payments_Retry" returned
// by one page and "payments-retry" returned by the next count once. The
// flow-wide order slice preserves first-seen order across attempts, which is
// what makes Discovered deterministic without sorting.
//
// A terminal attempt accepts no further identifiers. This is not a safety
// barrier against races (the lock provides that) but a bookkeeping rule: after
// CompleteAttempt the record is closed, and appending to it would make the audit
// trail disagree with the value the client returned to its caller.
func (s *State) RecordReturned(number int, ids []string) error {
	s.mu.Lock()
	defer s.mu.Unlock()

	attempt, ok := s.attempts[number]
	if !ok {
		return fmt.Errorf("%w: %d", ErrUnknownAttempt, number)
	}
	if attempt.Completed {
		return fmt.Errorf("discovery: attempt %d is already complete and cannot accept results", number)
	}

	seenThisAttempt := make(map[string]struct{}, len(attempt.Returned))
	for _, existing := range attempt.Returned {
		seenThisAttempt[existing] = struct{}{}
	}

	for _, id := range ids {
		normalized := catalog.Normalize(id)
		if normalized == "" {
			// An empty identifier cannot name a workflow and would poison the
			// discovered set with a key that Contains("") would match.
			continue
		}
		if _, duplicate := seenThisAttempt[normalized]; duplicate {
			continue
		}
		seenThisAttempt[normalized] = struct{}{}
		attempt.Returned = append(attempt.Returned, normalized)

		if _, known := s.discovered[normalized]; known {
			continue
		}
		s.discovered[normalized] = struct{}{}
		s.order = append(s.order, normalized)
	}

	return nil
}

// CompleteAttempt marks the attempt terminal and records the failure text.
//
// Completing twice is an error rather than a no-op: a second completion almost
// always means two goroutines believed they owned the same attempt, and
// silently accepting it would hide the double call. The error text is stored as
// a string because the Attempt value is returned by copy to callers that must
// not be able to unwrap and inspect transient transport errors.
func (s *State) CompleteAttempt(number int, cause error) error {
	s.mu.Lock()
	defer s.mu.Unlock()

	attempt, ok := s.attempts[number]
	if !ok {
		return fmt.Errorf("%w: %d", ErrUnknownAttempt, number)
	}
	if attempt.Completed {
		return fmt.Errorf("discovery: attempt %d is already complete", number)
	}

	attempt.Completed = true
	if cause != nil {
		attempt.Failure = cause.Error()
	}
	return nil
}

// Attempt returns a defensive copy of one attempt record.
//
// The copy includes its own label and result slices so that a caller iterating
// the returned value cannot observe a concurrent RecordReturned call halfway
// through, and cannot mutate the ledger by writing into the slices.
func (s *State) Attempt(number int) (Attempt, bool) {
	s.mu.RLock()
	defer s.mu.RUnlock()

	attempt, ok := s.attempts[number]
	if !ok {
		return Attempt{}, false
	}

	copied := *attempt
	copied.Labels = make(map[string]string, len(attempt.Labels))
	for key, value := range attempt.Labels {
		copied.Labels[key] = value
	}
	copied.Returned = append([]string(nil), attempt.Returned...)
	return copied, true
}

// Contains reports whether any attempt observed the workflow.
//
// This is the predicate the selection validator uses to reject a workflow that
// exists in the static catalog but was never offered by the upstream discovery
// service. Normalization matches the identifier rules used when the value was
// recorded, so a caller may pass any spelling the catalog accepts.
func (s *State) Contains(id string) bool {
	normalized := catalog.Normalize(id)
	if normalized == "" {
		return false
	}

	s.mu.RLock()
	defer s.mu.RUnlock()
	_, ok := s.discovered[normalized]
	return ok
}

// Discovered returns the identifiers observed so far, in first-seen order.
//
// The result is a copy. First-seen order is preserved rather than sorted
// because callers use the slice for audit output and for "what did the upstream
// service say first" diagnostics, and sorting would destroy that information;
// callers that need a stable presentation order sort the copy themselves.
func (s *State) Discovered() []string {
	s.mu.RLock()
	defer s.mu.RUnlock()

	if len(s.order) == 0 {
		return nil
	}
	return append([]string(nil), s.order...)
}
