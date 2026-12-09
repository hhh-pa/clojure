package main

import (
	"bytes"
	"strings"
	"testing"
)

func TestNormalize(t *testing.T) {
	input := "Clojure 1.13.0\nuser=> \nuser=> (inc 1)\n2\nFull report at: /tmp/x.edn\nfoo.bar=> nil\n"
	var got bytes.Buffer
	if err := normalize(strings.NewReader(input), &got); err != nil {
		t.Fatal(err)
	}
	if want := "(inc 1)\n2\nnil\n"; got.String() != want {
		t.Fatalf("normalize = %q, want %q", got.String(), want)
	}
}
