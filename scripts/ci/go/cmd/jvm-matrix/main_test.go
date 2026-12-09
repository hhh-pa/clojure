package main

import "testing"

func TestParseJavaHome(t *testing.T) {
	got := parseJavaHome("Property settings:\n    java.home = /jdk/Contents/Home\n    java.version = 24\n")
	if got != "/jdk/Contents/Home" {
		t.Fatalf("parseJavaHome = %q", got)
	}
}
