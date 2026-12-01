package discovery

import (
	"context"
	"errors"
	"fmt"
	"time"
)

// Transport is the upstream workflow-service dependency.
//
// It is an interface rather than a concrete HTTP client so that the retry
// behaviour, the state ledger, and the selection validator can all be exercised
// without a network. Implementations are expected to honour context
// cancellation and to return whatever identifiers they managed to read even
// when the call fails partway through a page; the client records those partial
// results before it decides whether to retry.
type Transport interface {
	List(ctx context.Context, filters Filters) ([]string, error)
}

// The ledger contract between Client and State is worth stating explicitly,
// because the two types are usually read in isolation:
//
//   - BeginAttempt is called exactly once per upstream call, before the call.
//   - RecordReturned is called at most once per attempt, and only when the
//     transport returned at least one identifier. Skipping the call for an
//     empty result keeps an attempt record distinguishable from a no-op.
//   - CompleteAttempt is called exactly once per started attempt on every path,
//     including error paths. The one exception is a RecordReturned failure,
//     where the client completes the attempt with the bookkeeping error so that
//     the ledger still reaches a terminal state.
//
// Because every started attempt is closed, a non-terminal attempt observed by a
// concurrent reader means the discovery call is still in flight, not that the
// client forgot to close it.
//
// The client never inspects the ledger directly. It reads back the attempt it
// just completed in order to return the deduplicated, normalized identifier
// list, which is why a successful Discover returns the ledger's view rather than
// the transport's raw slice.

// ClientOptions tunes the retry loop.
//
// All fields are optional. Zero values select the defaults documented on
// NewClient, which keeps call sites short while still allowing tests to replace
// the sleep with a no-op so that retry tests do not spend real time waiting.
type ClientOptions struct {
	// MaxAttempts is the total number of upstream calls, including the first.
	// Zero selects the default of three; a negative value is rejected because
	// "negative attempts" is a configuration mistake, not a policy.
	MaxAttempts int
	// Sleep waits between attempts. Nil selects a context-aware timer so a
	// cancelled caller returns without waiting out the full backoff.
	Sleep func(context.Context, time.Duration) error
	// Backoff computes the delay before the given attempt number. Nil selects
	// an exponential delay capped at one second.
	Backoff func(attempt int) time.Duration
}

// Client drives discovery against a Transport and records every call in a
// State ledger.
//
// A Client is safe for concurrent use as long as the Transport is, because the
// only mutable field it touches is the State, which owns its own lock. The
// options struct is copied at construction and never written afterwards.
type Client struct {
	transport Transport
	state     *State
	options   ClientOptions
}

// NewClient validates the dependencies and applies retry defaults.
//
// The defaults are three total attempts, a fifty millisecond base delay that
// doubles per attempt, and a one second ceiling. The ceiling matters more than
// the base: an upstream incident should not turn into a client that sleeps for
// minutes while a caller waits on a request deadline. With the default schedule
// the delays are 50ms, 100ms, 200ms and so on, capped at one second, so even a
// long budget cannot exceed one second of waiting per retry.
//
// Defaults are applied to a copy of the options struct. A caller that reuses one
// ClientOptions value across several NewClient calls therefore observes no
// mutation, and a test that sets only MaxAttempts still gets the real backoff
// unless it also replaces Sleep.
//
// A nil transport or nil state is a programming error and is reported as such,
// not defaulted. A negative MaxAttempts is rejected for the same reason: zero is
// the documented "use the default" signal, and a negative value almost always
// means an arithmetic mistake upstream of this call.
func NewClient(transport Transport, state *State, options ClientOptions) (*Client, error) {
	if transport == nil {
		return nil, errors.New("discovery: transport must not be nil")
	}
	if state == nil {
		return nil, errors.New("discovery: state must not be nil")
	}
	if options.MaxAttempts < 0 {
		return nil, fmt.Errorf("discovery: max attempts must not be negative, got %d", options.MaxAttempts)
	}

	resolved := options
	if resolved.MaxAttempts == 0 {
		resolved.MaxAttempts = 3
	}
	if resolved.Sleep == nil {
		resolved.Sleep = func(ctx context.Context, delay time.Duration) error {
			if delay <= 0 {
				return nil
			}
			timer := time.NewTimer(delay)
			defer timer.Stop()
			select {
			case <-ctx.Done():
				return ctx.Err()
			case <-timer.C:
				return nil
			}
		}
	}
	if resolved.Backoff == nil {
		resolved.Backoff = func(attempt int) time.Duration {
			if attempt < 1 {
				attempt = 1
			}
			delay := 50 * time.Millisecond
			for i := 1; i < attempt && delay < time.Second; i++ {
				delay *= 2
			}
			if delay > time.Second {
				delay = time.Second
			}
			return delay
		}
	}

	return &Client{transport: transport, state: state, options: resolved}, nil
}

// Discover resolves a signal to the identifiers the upstream service offered.
//
// The loop has four behaviours worth stating explicitly, because each one is a
// deliberate choice rather than an accident of implementation:
//
//  1. Every call gets a fresh attempt number from the ledger, and the ledger is
//     never reset between calls. A workflow seen in attempt 1 therefore remains
//     discoverable even if attempts 2 and 3 fail.
//  2. Identifiers returned alongside an error are recorded before the error is
//     examined. A page that failed halfway still proves that the workflows it
//     named exist upstream, and discarding them would make selection depend on
//     which page the failure happened to hit.
//  3. The error from a failed attempt is recorded on that attempt and returned
//     only after the retry budget is exhausted, wrapped in RetryError together
//     with the identifiers discovered so far.
//  4. Cancellation is permanent. A cancelled context is not retried, because the
//     caller has already decided to stop waiting; a deadline exceeded is
//     retried, because the next attempt gets a fresh attempt-level deadline.
//
// Worked example. Suppose the budget is three attempts and the transport is
// flaky:
//
//	attempt 1: []string{"payments-retry"}, nil
//	  -> recorded, attempt completed, Discover returns ["payments-retry"]
//
//	attempt 1: []string{"payments-retry", "cache-warm"}, transport error
//	  -> both identifiers recorded, attempt marked failed, retry
//	attempt 2: []string{"cache-warm"}, transport error
//	  -> duplicate ignored, attempt marked failed, retry
//	attempt 3: nil, transport error
//	  -> attempt marked failed, budget exhausted
//	  -> RetryError{Attempts: 3, Discovered: [payments-retry cache-warm]}
//
// The selection validator will accept both identifiers in the second scenario
// even though Discover returned an error, because the upstream service did name
// them. That is intentional: refusing to act on a workflow that was observed
// would turn a transient upstream fault into a total outage.
//
// The signal's namespace is not translated into a filter here. Producers that
// scope workflows by namespace already include a namespace label in
// Signal.Labels; synthesizing an extra constraint would double-count it and
// would break catalogs that spell the label differently.
func (c *Client) Discover(ctx context.Context, signal Signal) ([]string, error) {
	if ctx == nil {
		ctx = context.Background()
	}

	filters := FiltersFromSignal(signal)
	var lastErr error
	attemptsUsed := 0

	for attempt := 1; attempt <= c.options.MaxAttempts; attempt++ {
		if err := ctx.Err(); err != nil {
			return nil, err
		}

		attemptsUsed = attempt
		number := c.state.BeginAttempt(filters.MatchLabels)
		ids, err := c.transport.List(ctx, filters)

		if len(ids) > 0 {
			if recordErr := c.state.RecordReturned(number, ids); recordErr != nil {
				_ = c.state.CompleteAttempt(number, recordErr)
				return nil, recordErr
			}
		}

		if err == nil {
			if completeErr := c.state.CompleteAttempt(number, nil); completeErr != nil {
				return nil, completeErr
			}
			record, ok := c.state.Attempt(number)
			if !ok {
				return nil, fmt.Errorf("%w: %d", ErrUnknownAttempt, number)
			}
			return record.Returned, nil
		}

		if completeErr := c.state.CompleteAttempt(number, err); completeErr != nil {
			return nil, completeErr
		}
		lastErr = err

		if !retryable(err) {
			break
		}
		if attempt == c.options.MaxAttempts {
			break
		}
		if sleepErr := c.options.Sleep(ctx, c.options.Backoff(attempt)); sleepErr != nil {
			return nil, sleepErr
		}
	}

	return nil, &RetryError{
		Attempts:   attemptsUsed,
		Discovered: c.state.Discovered(),
		Last:       lastErr,
	}
}

// retryable reports whether another attempt is worth making.
//
// Cancellation is the only category treated as permanent. Errors that wrap a
// cancellation are detected with errors.Is so that a transport which decorates
// the context error still short-circuits the loop. Everything else, including
// deadline expiry and transport-level failures, is retried while budget
// remains: the retry loop is the only place that knows the budget, so it must
// not push that policy down into the transport.
func retryable(err error) bool {
	if err == nil {
		return false
	}
	if errors.Is(err, context.Canceled) {
		return false
	}
	return true
}

// RetryError is returned when every permitted attempt failed.
//
// It carries the identifiers discovered across all attempts, including attempts
// that failed after a partial page, so that a caller can decide whether the
// failure is total or whether a usable subset was observed. Last is the final
// attempt's error; it is exposed as a field rather than through Unwrap because
// callers that want to inspect it should do so explicitly after checking
// Attempts.
type RetryError struct {
	// Attempts is the number of upstream calls actually made.
	Attempts int
	// Discovered is a snapshot of the flow-wide discovered set at give-up time.
	Discovered []string
	// Last is the error from the final attempt.
	Last error
}

// Error implements the error interface.
func (e *RetryError) Error() string {
	if e == nil {
		return "<nil>"
	}
	if e.Last == nil {
		return fmt.Sprintf("discovery: gave up after %d attempt(s)", e.Attempts)
	}
	return fmt.Sprintf(
		"discovery: gave up after %d attempt(s) with %d discovered: %v",
		e.Attempts, len(e.Discovered), e.Last,
	)
}
