// Package selection turns a catalog entry plus discovery evidence into an
// allow or reject decision, and orders the allowed workflows for presentation.
//
// The package is the only place where catalog membership and discovery-state
// membership are combined. Keeping that combination here (rather than in the
// tool layer) means every caller gets the same fail-closed behaviour, including
// callers that were added after the original design review.
//
// # Lifecycle and trust model
//
// The two inputs have different lifetimes and different trust levels. The
// catalog is operator-authored configuration: it changes on deploy, it is
// validated at load time, and it describes what could ever run. The discovery
// state is request-scoped evidence: it is produced by an upstream service
// during one discovery flow, it may be partial, and it describes what may run
// right now. Selection is the join of the two, and the join is deliberately
// fail-closed: an identifier that is missing from either input is rejected.
//
// Rejections are values, not panics, and they carry a stable reason token so
// that the audit recorder and the dashboards can group them. A caller that
// wants a boolean can use IsAllowed; a caller that wants to explain a rejection
// to an operator must use Validate and inspect RejectionError.Reason.
//
// # Concurrency
//
// Validator holds no mutable state after construction, catalog.Catalog is
// immutable after NewCatalog, and discovery.State synchronizes its own access.
// A single Validator may therefore serve concurrent requests. The discovery
// state must be the same instance the discovery client wrote to; constructing a
// second, empty State and passing it here produces a validator that rejects
// every workflow as undiscovered, which is the correct and intended outcome.
package selection

import (
	"errors"
	"fmt"
	"strings"

	"synthetic/go-multichunk-workflow/internal/catalog"
	"synthetic/go-multichunk-workflow/internal/discovery"
)

// Validator decides whether a workflow may be selected for the current signal.
//
// A Validator holds no mutable state of its own. The catalog is immutable after
// construction and the discovery state is internally synchronized, so one
// Validator may serve concurrent requests without additional locking.
type Validator struct {
	catalog           *catalog.Catalog
	state             *discovery.State
	requireDiscovered bool
}

// NewValidator builds a Validator over a catalog and an optional discovery
// state.
//
// Passing a nil state is allowed and produces a validator that fails closed when
// discovery membership is required, which is the safe configuration for a
// caller that forgot to wire the state through. Administrative tooling that
// inspects the catalog outside a discovery flow should pass nil state together
// with WithRequireDiscovered(false); the two choices are deliberately separate
// so that "no state yet" cannot silently mean "no requirement".
//
// Passing nil for the catalog is an error: without a catalog there is nothing to
// validate against, and a validator that silently allowed everything would
// defeat the purpose of the type. Options are applied in order after the
// defaults, so a later option wins over an earlier one.
func NewValidator(workflowCatalog *catalog.Catalog, state *discovery.State, options ...func(*Validator)) (*Validator, error) {
	if workflowCatalog == nil {
		return nil, errors.New("selection: catalog must not be nil")
	}

	validator := &Validator{
		catalog:           workflowCatalog,
		state:             state,
		requireDiscovered: true,
	}
	for _, option := range options {
		if option != nil {
			option(validator)
		}
	}
	return validator, nil
}

// WithRequireDiscovered overrides the discovery-membership requirement.
//
// The default is true. Disabling it is intended for pre-flight checks that need
// to answer "is this identifier in the catalog?" without claiming that the
// workflow is currently selectable; production selection paths should leave the
// default alone.
func WithRequireDiscovered(required bool) func(*Validator) {
	return func(validator *Validator) {
		validator.requireDiscovered = required
	}
}

// Validate returns the catalog entry for id when the workflow may be selected.
//
// The checks run in a fixed order and the first failure wins:
//
//  1. The identifier must resolve in the catalog. An unknown identifier is a
//     client error and is rejected with a RejectionError whose Reason is
//     "unknown_workflow".
//  2. When discovery membership is required, the identifier must appear in the
//     discovery state. A workflow that is valid in the catalog but was never
//     returned by the upstream service is rejected with Reason
//     "undiscovered_workflow". This is the fail-closed guard the service exists
//     to enforce: the catalog says what could run, discovery says what may run
//     now.
//  3. When discovery membership is required but no state was supplied at
//     construction, the request is rejected with "discovery_state_unavailable".
//     Missing evidence is not evidence of membership.
//
// The distinction between step 1 and step 2 is the reason this type takes both
// a catalog and a state: a stale identifier (the workflow was deleted) and an
// unoffered identifier (the workflow exists but the upstream service did not
// return it for this signal) require different operator responses, and collapse
// them into one "invalid" error would make the audit trail useless for triage.
//
// The returned Workflow is the catalog's defensive copy, so callers may
// annotate it freely.
func (v *Validator) Validate(id string) (catalog.Workflow, error) {
	if v == nil || v.catalog == nil {
		return catalog.Workflow{}, &RejectionError{ID: id, Reason: "validator_unavailable"}
	}

	workflow, ok := v.catalog.Lookup(id)
	if !ok {
		return catalog.Workflow{}, &RejectionError{
			ID:     id,
			Reason: "unknown_workflow",
			Detail: "identifier does not resolve in the workflow catalog",
		}
	}

	if v.requireDiscovered {
		if v.state == nil {
			// Fail closed. A validator configured to require discovery evidence
			// but constructed without a ledger cannot prove membership, and
			// treating "cannot prove" as "allowed" is exactly the failure mode
			// this package exists to prevent. Administrative callers that
			// genuinely want catalog-only checks must opt out explicitly with
			// WithRequireDiscovered(false).
			return catalog.Workflow{}, &RejectionError{
				ID:     workflow.ID,
				Reason: "discovery_state_unavailable",
				Detail: "discovery membership is required but no state was supplied",
			}
		}
		if !v.state.Contains(workflow.ID) {
			return catalog.Workflow{}, &RejectionError{
				ID:     workflow.ID,
				Reason: "undiscovered_workflow",
				Detail: "workflow is catalog-valid but was not returned by discovery",
			}
		}
	}

	return workflow, nil
}

// IsAllowed is the boolean form of Validate.
//
// It exists because several call sites only need a predicate for filtering a
// list, and threading an error through every branch made those call sites
// harder to read. The boolean form deliberately discards the rejection reason;
// callers that need to explain a rejection must call Validate.
//
// Cost note: IsAllowed is not cheaper than Validate. Validate resolves the
// catalog entry and, on success, returns a defensive copy that IsAllowed then
// discards. In a loop over thousands of identifiers that copy is measurable, so
// a hot path should call Validate directly and ignore the workflow value rather
// than paying for a copy it cannot use. The convenience is for readability in
// cold paths, not a performance optimization.
func (v *Validator) IsAllowed(id string) bool {
	_, err := v.Validate(id)
	return err == nil
}

// ValidateAll validates a batch and partitions the results.
//
// Accepted workflows are returned in input order so that the caller's
// presentation order is preserved. Rejections are returned alongside them
// rather than aborting the batch, because a single stale identifier in a
// operator-supplied list should not prevent the remaining valid selections.
// Unknown-identifier rejections are still reported per item, and the rejected
// slice preserves input order as well, which lets a caller zip the two slices
// back into the original request when it needs to explain every line.
//
// Duplicate identifiers are not deduplicated. A caller that sends the same
// workflow twice receives it twice, because the batch is a request log as much
// as a selection: silently collapsing duplicates would make the accepted count
// disagree with the audit records produced for the same call.
//
// An empty input returns nil, nil rather than two empty slices, so that a caller
// rendering "nothing selected" does not have to distinguish empty from absent.
// When every identifier is accepted the rejected slice is nil, and vice versa.
func (v *Validator) ValidateAll(ids []string) ([]catalog.Workflow, []error) {
	if len(ids) == 0 {
		return nil, nil
	}

	accepted := make([]catalog.Workflow, 0, len(ids))
	rejected := make([]error, 0)
	for _, id := range ids {
		workflow, err := v.Validate(id)
		if err != nil {
			rejected = append(rejected, err)
			continue
		}
		accepted = append(accepted, workflow)
	}

	if len(rejected) == 0 {
		rejected = nil
	}
	return accepted, rejected
}

// RejectionError explains why a workflow was not selectable.
//
// Reason is a stable machine-readable token intended for metrics labels and
// dashboards; Detail is prose for humans. Splitting them keeps a dashboard
// grouping on Reason from breaking when the wording of Detail changes. The
// reason set is closed by convention: unknown_workflow, undiscovered_workflow,
// and validator_unavailable. The audit recorder counts reason tokens, so adding
// a new one creates a new dashboard series and should be treated as a
// user-visible change.
//
// RejectionError intentionally has no Unwrap. There is no underlying error to
// recover: the rejection is the outcome of a policy check, not a wrapped
// failure. Callers that need to branch should compare Reason directly, which is
// cheaper and survives message rewording.
type RejectionError struct {
	// ID is the identifier as presented by the caller.
	ID string
	// Reason is one of unknown_workflow, undiscovered_workflow, or
	// validator_unavailable.
	Reason string
	// Detail is an optional human-readable explanation.
	Detail string
}

// Error implements the error interface.
func (e *RejectionError) Error() string {
	if e == nil {
		return "<nil>"
	}
	identifier := strings.TrimSpace(e.ID)
	if identifier == "" {
		identifier = "<empty>"
	}
	if e.Detail == "" {
		return fmt.Sprintf("selection: workflow %q rejected: %s", identifier, e.Reason)
	}
	return fmt.Sprintf("selection: workflow %q rejected: %s (%s)", identifier, e.Reason, e.Detail)
}
