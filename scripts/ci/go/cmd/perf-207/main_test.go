package main

import (
	"reflect"
	"testing"
)

func TestNormalizeLines(t *testing.T) {
	input := []byte("first \t\r\nsecond\u2028third\v")
	got := normalizeLines(input)
	want := []string{"first", "second", "third"}
	if !reflect.DeepEqual(got, want) {
		t.Fatalf("normalizeLines = %#v, want %#v", got, want)
	}
}

func TestRootedPath(t *testing.T) {
	if got, want := rootedPath("/repo", "rust/target/clojure-rs"), "/repo/rust/target/clojure-rs"; got != want {
		t.Fatalf("rootedPath = %q, want %q", got, want)
	}
	if got, want := rootedPath("/repo", "/tmp/clojure-rs"), "/tmp/clojure-rs"; got != want {
		t.Fatalf("rootedPath absolute = %q, want %q", got, want)
	}
}
