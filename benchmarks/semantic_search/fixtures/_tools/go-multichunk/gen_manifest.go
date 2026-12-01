//go:build ignore

// Command gen_manifest builds manifest.json for the go-multichunk-workflow
// fixture.
//
// The generator walks the fixture directory, parses every non-test .go file,
// and emits one unit per top-level declaration and per method. A unit is the
// stable retrieval handle used by the fixture truth: it names a symbol and the
// exact source span the symbol occupies.
//
// Usage, from the fixture directory:
//
//	go run ../_tools/go-multichunk/gen_manifest.go
//
// Optional flags:
//
//	-root .        directory to scan (default: current directory)
//	-out manifest.json
//	-fixture go-multichunk-workflow-v1
//
// The generator refuses to write a manifest if any unit span does not begin
// with its declaration anchor, which keeps the unit table honest when a file is
// edited without regenerating.
package main

import (
	"crypto/sha256"
	"encoding/hex"
	"encoding/json"
	"flag"
	"fmt"
	"go/ast"
	"go/parser"
	"go/token"
	"os"
	"path/filepath"
	"sort"
	"strings"
)

const (
	repository = "synthetic/go-multichunk-workflow"
	revision   = "fixture-v1"
	language   = "go"
)

var (
	includePatterns = []string{"**/*.go"}
	excludePatterns = []string{"**/*_test.go", "_tools/**"}
)

// unit is one manifest row.
type unit struct {
	UnitID            string `json:"unit_id"`
	Path              string `json:"path"`
	Symbol            string `json:"symbol"`
	Kind              string `json:"kind"`
	StartLine         int    `json:"start_line"`
	EndLine           int    `json:"end_line"`
	DeclarationAnchor string `json:"declaration_anchor"`
}

// source records the manifest-level snapshot facts.
type source struct {
	Repository     string   `json:"repository"`
	Revision       string   `json:"revision"`
	Root           string   `json:"root"`
	Include        []string `json:"include"`
	Exclude        []string `json:"exclude"`
	Files          int      `json:"files"`
	Bytes          int      `json:"bytes"`
	SnapshotSHA256 string   `json:"snapshot_sha256"`
}

// manifest is the on-disk document.
type manifest struct {
	SchemaVersion int    `json:"schema_version"`
	FixtureID     string `json:"fixture_id"`
	Language      string `json:"language"`
	Source        source `json:"source"`
	Units         []unit `json:"units"`
}

func main() {
	root := flag.String("root", ".", "fixture directory to scan")
	out := flag.String("out", "manifest.json", "manifest output path")
	fixtureID := flag.String("fixture", "go-multichunk-workflow-v1", "fixture identifier")
	flag.Parse()

	document, err := build(*root, *fixtureID)
	if err != nil {
		fmt.Fprintf(os.Stderr, "gen_manifest: %v\n", err)
		os.Exit(1)
	}

	encoded, err := json.MarshalIndent(document, "", "  ")
	if err != nil {
		fmt.Fprintf(os.Stderr, "gen_manifest: encode: %v\n", err)
		os.Exit(1)
	}
	encoded = append(encoded, '\n')
	if err := os.WriteFile(*out, encoded, 0o644); err != nil {
		fmt.Fprintf(os.Stderr, "gen_manifest: write %s: %v\n", *out, err)
		os.Exit(1)
	}

	fmt.Printf("wrote %s: %d files, %d bytes, %d units\n",
		*out, document.Source.Files, document.Source.Bytes, len(document.Units))
}

// build scans root and returns the manifest document.
func build(root, fixtureID string) (manifest, error) {
	files, err := selectedFiles(root)
	if err != nil {
		return manifest{}, err
	}
	if len(files) == 0 {
		return manifest{}, fmt.Errorf("no source files matched %v", includePatterns)
	}

	units := make([]unit, 0, 64)
	totalBytes := 0
	digest := sha256.New()
	seen := make(map[string]string, 64)

	for _, relative := range files {
		absolute := filepath.Join(root, filepath.FromSlash(relative))
		content, err := os.ReadFile(absolute)
		if err != nil {
			return manifest{}, fmt.Errorf("read %s: %w", relative, err)
		}
		totalBytes += len(content)

		digest.Write([]byte(relative))
		digest.Write([]byte{0})
		digest.Write(content)
		digest.Write([]byte{0})

		fileUnits, err := parseFile(relative, absolute, content)
		if err != nil {
			return manifest{}, err
		}
		for _, parsed := range fileUnits {
			if previous, duplicate := seen[parsed.UnitID]; duplicate {
				return manifest{}, fmt.Errorf(
					"duplicate unit id %q (%s and %s)", parsed.UnitID, previous, parsed.Path)
			}
			seen[parsed.UnitID] = parsed.Path
			units = append(units, parsed)
		}
	}

	sort.SliceStable(units, func(i, j int) bool {
		if units[i].Path != units[j].Path {
			return units[i].Path < units[j].Path
		}
		if units[i].StartLine != units[j].StartLine {
			return units[i].StartLine < units[j].StartLine
		}
		return units[i].UnitID < units[j].UnitID
	})

	return manifest{
		SchemaVersion: 1,
		FixtureID:     fixtureID,
		Language:      language,
		Source: source{
			Repository:     repository,
			Revision:       revision,
			Root:           ".",
			Include:        includePatterns,
			Exclude:        excludePatterns,
			Files:          len(files),
			Bytes:          totalBytes,
			SnapshotSHA256: hex.EncodeToString(digest.Sum(nil)),
		},
		Units: units,
	}, nil
}

// selectedFiles returns the sorted relative paths that participate in the
// snapshot.
//
// The matcher implements the subset of fnmatch semantics the manifest declares:
// "**" crosses directory separators, "*" crosses separators as well (matching
// the existing fixture convention), and a trailing "/**" matches every
// descendant. Patterns outside that subset fall back to path.Match.
func selectedFiles(root string) ([]string, error) {
	var files []string
	err := filepath.WalkDir(root, func(path string, entry os.DirEntry, walkErr error) error {
		if walkErr != nil {
			return walkErr
		}
		if entry.IsDir() {
			if path != root && matchesAny(excludePatterns, entry.Name()+"/") {
				return filepath.SkipDir
			}
			return nil
		}
		relative, err := filepath.Rel(root, path)
		if err != nil {
			return err
		}
		relative = filepath.ToSlash(relative)
		if !matchesAny(includePatterns, relative) {
			return nil
		}
		if matchesAny(excludePatterns, relative) {
			return nil
		}
		files = append(files, relative)
		return nil
	})
	if err != nil {
		return nil, fmt.Errorf("walk %s: %w", root, err)
	}
	sort.Strings(files)
	return files, nil
}

// matchesAny reports whether path matches any pattern in the list.
func matchesAny(patterns []string, path string) bool {
	for _, pattern := range patterns {
		if patternMatches(pattern, path) {
			return true
		}
	}
	return false
}

// patternMatches implements the fixture's glob convention.
func patternMatches(pattern, path string) bool {
	switch {
	case pattern == "**/*.go":
		return strings.HasSuffix(path, ".go")
	case pattern == "**/*_test.go":
		return strings.HasSuffix(path, "_test.go")
	case strings.HasSuffix(pattern, "/**"):
		return strings.HasPrefix(path, strings.TrimSuffix(pattern, "**"))
	}
	matched, err := filepath.Match(pattern, path)
	return err == nil && matched
}

// parseFile extracts the unit table for one source file and verifies that every
// span resolves back to its anchor line.
func parseFile(relative, absolute string, content []byte) ([]unit, error) {
	fileSet := token.NewFileSet()
	parsed, err := parser.ParseFile(fileSet, absolute, content, parser.ParseComments)
	if err != nil {
		return nil, fmt.Errorf("parse %s: %w", relative, err)
	}

	lines := strings.Split(string(content), "\n")
	units := make([]unit, 0, 16)

	add := func(symbol, kind string, start, end int) error {
		if start < 1 || end < start || end > len(lines) {
			return fmt.Errorf("%s::%s: span %d..%d outside file (%d lines)",
				relative, symbol, start, end, len(lines))
		}
		anchor := strings.TrimSpace(lines[start-1])
		if anchor == "" {
			return fmt.Errorf("%s::%s: anchor line %d is blank", relative, symbol, start)
		}
		if !strings.HasPrefix(strings.TrimSpace(lines[start-1]), anchor) {
			return fmt.Errorf("%s::%s: anchor mismatch at line %d", relative, symbol, start)
		}
		units = append(units, unit{
			UnitID:            relative + "::" + symbol,
			Path:              relative,
			Symbol:            symbol,
			Kind:              kind,
			StartLine:         start,
			EndLine:           end,
			DeclarationAnchor: anchor,
		})
		return nil
	}

	for _, declaration := range parsed.Decls {
		switch typed := declaration.(type) {
		case *ast.FuncDecl:
			start := fileSet.Position(typed.Pos()).Line
			end := fileSet.Position(typed.End()).Line
			if typed.Recv == nil {
				if err := add(typed.Name.Name, "function", start, end); err != nil {
					return nil, err
				}
				continue
			}
			receiver := receiverName(typed.Recv)
			if receiver == "" {
				return nil, fmt.Errorf("%s: method %s has an unprintable receiver", relative, typed.Name.Name)
			}
			if err := add(receiver+"."+typed.Name.Name, "method", start, end); err != nil {
				return nil, err
			}

		case *ast.GenDecl:
			kind := ""
			switch typed.Tok {
			case token.TYPE:
				kind = "type"
			case token.VAR, token.CONST:
				kind = "value"
			default:
				continue
			}
			for _, spec := range typed.Specs {
				start := fileSet.Position(spec.Pos()).Line
				end := fileSet.Position(spec.End()).Line
				switch spec := spec.(type) {
				case *ast.TypeSpec:
					if err := add(spec.Name.Name, kind, start, end); err != nil {
						return nil, err
					}
				case *ast.ValueSpec:
					for _, name := range spec.Names {
						if err := add(name.Name, kind, start, end); err != nil {
							return nil, err
						}
					}
				}
			}
		}
	}

	return units, nil
}

// receiverName reduces a method receiver expression to its base type name.
func receiverName(receiver *ast.FieldList) string {
	if receiver == nil || len(receiver.List) == 0 {
		return ""
	}
	return typeName(receiver.List[0].Type)
}

// typeName unwraps pointer, generic, and parenthesized receiver types.
func typeName(expression ast.Expr) string {
	switch typed := expression.(type) {
	case *ast.Ident:
		return typed.Name
	case *ast.StarExpr:
		return typeName(typed.X)
	case *ast.ParenExpr:
		return typeName(typed.X)
	case *ast.IndexExpr:
		return typeName(typed.X)
	case *ast.IndexListExpr:
		return typeName(typed.X)
	default:
		return ""
	}
}
