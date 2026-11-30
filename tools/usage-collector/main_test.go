package main

import (
	"encoding/base64"
	"encoding/json"
	"io"
	"net/http"
	"os"
	"path/filepath"
	"strings"
	"testing"
	"time"
)

type rt func(*http.Request) (*http.Response, error)

func (f rt) RoundTrip(r *http.Request) (*http.Response, error) { return f(r) }

func reply(status int, body string, hdr ...string) *http.Response {
	h := http.Header{}
	for i := 0; i+1 < len(hdr); i += 2 {
		h.Set(hdr[i], hdr[i+1])
	}
	return &http.Response{StatusCode: status, Header: h, Body: io.NopCloser(strings.NewReader(body))}
}

func fakeNet(t *testing.T, f rt) {
	old := client.Transport
	client.Transport = f
	t.Cleanup(func() { client.Transport = old })
}

func account(t *testing.T, provider string) (root string, a Account) {
	t.Helper()
	root = filepath.Join(t.TempDir(), "accounts")
	dir := filepath.Join(root, provider+"-1")
	if err := os.MkdirAll(dir, 0o700); err != nil {
		t.Fatal(err)
	}
	a, err := accountFor(root, dir, provider)
	if err != nil {
		t.Fatal(err)
	}
	return root, a
}

func TestAccountForRejects(t *testing.T) {
	root, a := account(t, "grok")
	if _, err := accountFor(root, a.Dir, "codex"); err == nil {
		t.Fatal("codex accepted")
	}
	if _, err := accountFor(root, a.Dir, "claude"); err == nil {
		t.Fatal("provider mismatch accepted")
	}
	if _, err := accountFor(root, root, "grok"); err == nil {
		t.Fatal("root accepted")
	}
	other := filepath.Join(t.TempDir(), "grok-2")
	os.Mkdir(other, 0o700)
	if _, err := accountFor(root, other, "grok"); err == nil {
		t.Fatal("outside dir accepted")
	}
	link := filepath.Join(root, "grok-3")
	os.Symlink(other, link)
	if _, err := accountFor(root, link, "grok"); err == nil {
		t.Fatal("symlink accepted")
	}
}

func TestFetchGrokSanitized(t *testing.T) {
	_, a := account(t, "grok")
	os.WriteFile(filepath.Join(a.Dir, "auth.json"),
		[]byte(`{"https://auth.x.ai::x":{"key":"SECRET","email":"me@example.com"}}`), 0o600)
	fakeNet(t, func(r *http.Request) (*http.Response, error) {
		if r.Header.Get("Authorization") != "Bearer SECRET" {
			t.Errorf("auth header %q", r.Header.Get("Authorization"))
		}
		return reply(200, `{"config":{"creditUsagePercent":"12.5","billingPeriodEnd":"2026-12-01T00:00:00Z"}}`), nil
	})
	b, _ := json.Marshal(fetch(a))
	var s Service
	if err := json.Unmarshal(b, &s); err != nil || len(s.Limits) != 1 || s.Limits[0].Used != 12.5 || s.FetchedAt.IsZero() || s.AccountName != "me@example.com" {
		t.Fatalf("%s %v", b, err)
	}
	if strings.Contains(string(b), "SECRET") || strings.Contains(string(b), `"email"`) || strings.Count(string(b), "example.com") != 1 {
		t.Fatalf("leak: %s", b)
	}
}

func TestDisplayEmailRejectsOpaque(t *testing.T) {
	for _, bad := range []string{"", "user_123", "Me <me@example.com>", "a@b.c, d@e.f", "me@example.com\n", strings.Repeat("a", 250) + "@example.com"} {
		if got := displayEmail(bad); got != "" {
			t.Errorf("accepted %q", bad)
		}
	}
	if displayEmail("me@example.com") != "me@example.com" {
		t.Fatal("rejected plain email")
	}
}

func TestFetchFailures(t *testing.T) {
	_, a := account(t, "opencode")
	if f := fetch(a).(failure); f.Err != "account not linked" {
		t.Fatalf("%+v", f)
	}
	os.MkdirAll(filepath.Join(a.Dir, "opencode"), 0o700)
	os.WriteFile(filepath.Join(a.Dir, "opencode", "auth.json"), []byte(`{"opencode-go":{"key":"SECRET"}}`), 0o600)

	for _, tc := range []struct {
		name string
		res  func() (*http.Response, error)
		want failure
	}{
		{"429", func() (*http.Response, error) { return reply(429, "SECRET", "Retry-After", "600"), nil },
			failure{"rate limited", 600}},
		{"429 floor", func() (*http.Response, error) { return reply(429, ""), nil }, failure{"rate limited", 60}},
		{"401", func() (*http.Response, error) { return reply(401, ""), nil },
			failure{"login expired, link the account again", 3600}},
		{"500", func() (*http.Response, error) { return reply(500, "SECRET"), nil }, failure{"provider returned HTTP 500", 60}},
		{"bad json", func() (*http.Response, error) { return reply(200, "SECRET{"), nil }, failure{"usage unavailable", 60}},
		{"transport", func() (*http.Response, error) { return nil, io.ErrUnexpectedEOF }, failure{"usage unavailable", 60}},
	} {
		t.Run(tc.name, func(t *testing.T) {
			fakeNet(t, func(*http.Request) (*http.Response, error) { return tc.res() })
			if got := fetch(a); got != tc.want {
				t.Fatalf("got %+v want %+v", got, tc.want)
			}
		})
	}
}

func TestRetryAfter(t *testing.T) {
	now := time.Date(2026, 1, 1, 0, 0, 0, 0, time.UTC)
	if retryAfter("30", now) != 30*time.Second || retryAfter("garbage", now) != 0 ||
		retryAfter(now.Add(90*time.Second).Format(http.TimeFormat), now) != 90*time.Second {
		t.Fatal("retryAfter")
	}
}

func TestCursorLinkTokenViaPipe(t *testing.T) {
	_, a := account(t, "cursor")
	if linked(a) {
		t.Fatal("linked before link")
	}
	tok, err := readLine(strings.NewReader("user_1::eyJ.e30.sig\nrest"))
	if err != nil || tok != "user_1::eyJ.e30.sig" {
		t.Fatalf("%q %v", tok, err)
	}
	os.WriteFile(filepath.Join(a.Dir, "token"), []byte(tok), 0o600)
	if !linked(a) {
		t.Fatal("not linked")
	}
}

func TestScrubEnv(t *testing.T) {
	got := scrubEnv([]string{"PATH=/bin", "CLAUDE_CODE_OAUTH_TOKEN=x", "XAI_API_KEY=y"})
	if len(got) != 1 || got[0] != "PATH=/bin" {
		t.Fatalf("%v", got)
	}
}

func TestAntigravityNeedsLink(t *testing.T) {
	_, a := account(t, "antigravity")
	if f, ok := fetch(a).(failure); !ok || f.Err != "account not linked" {
		t.Fatalf("%+v", f)
	}
}

func TestParseClaudeGrants(t *testing.T) {
	s, err := parseClaude([]byte(`{"limits":[{"kind":"session","percent":12,"resets_at":"2026-10-25T05:40:00Z"}],"cedar_ember":{"eligible":true,"grants":[
		{"resets_left":2,"starts_at":"2026-11-01T00:00:00Z","ends_at":"2026-11-30T00:00:00Z","usable_now":true},
		{"resets_left":5,"starts_at":"2026-11-01T00:00:00Z","ends_at":"2026-11-30T00:00:00Z","paused":true}]}}`), time.Date(2026, 11, 10, 0, 0, 0, 0, time.UTC))
	if err != nil || len(s.Limits) != 1 || s.Limits[0].Name != "5h" || s.Tickets == nil || s.Tickets.Count != 2 || s.Tickets.Usable != 2 || len(s.Tickets.Expires) != 1 {
		t.Fatalf("%+v %v", s, err)
	}
	s, _ = parseClaude([]byte(`{"five_hour":{"utilization":7,"resets_at":"2026-10-25T05:40:00Z"},"seven_day":{"utilization":3}}`), time.Now())
	if len(s.Limits) != 2 || s.Limits[0].Used != 7 || s.Limits[1].Name != "Weekly" {
		t.Fatalf("legacy %+v", s)
	}
}

func TestRunRejectsBadArgs(t *testing.T) {
	var out, errb strings.Builder
	if run([]string{"fork-usage-v1", "fetch", "codex"}, os.Stdin, &out, &errb) != exitContract || out.Len() != 0 {
		t.Fatal("codex run not rejected")
	}
}

func TestClaudeExpiredRotation(t *testing.T) {
	bin := t.TempDir()
	os.WriteFile(filepath.Join(bin, "security"), []byte("#!/bin/sh\ncat >/dev/null 2>&1 </dev/null; exit 44\n"), 0o755)
	t.Setenv("PATH", bin+string(os.PathListSeparator)+os.Getenv("PATH"))
	_, a := account(t, "claude")
	old := `{"claudeAiOauth":{"accessToken":"OLD","refreshToken":"R1","expiresAt":1,"subscriptionType":"max"}}`
	os.WriteFile(filepath.Join(a.Dir, ".credentials.json"), []byte(old), 0o600)
	os.WriteFile(filepath.Join(a.Dir, ".claude.json"), []byte(`{"oauthAccount":{"emailAddress":"claude@example.com","accountUuid":"UUID"}}`), 0o600)
	fakeNet(t, func(r *http.Request) (*http.Response, error) {
		switch r.URL.Host {
		case "platform.claude.com":
			b, _ := io.ReadAll(r.Body)
			if !strings.Contains(string(b), `"refresh_token":"R1"`) {
				t.Errorf("refresh body %s", b)
			}
			return reply(200, `{"access_token":"NEW","refresh_token":"R2","expires_in":3600}`), nil
		case "api.anthropic.com":
			if r.Header.Get("Authorization") != "Bearer NEW" {
				t.Errorf("auth %q", r.Header.Get("Authorization"))
			}
			return reply(200, `{"limits":[{"kind":"weekly_all","percent":3,"resets_at":"2099-01-01T00:00:00Z"}],"cedar_ember":{"eligible":true,"grants":[{"resets_left":1,"starts_at":"2020-01-01T00:00:00Z","ends_at":"2099-01-01T00:00:00Z","usable_now":true}]}}`), nil
		}
		t.Errorf("unexpected host %s", r.URL.Host)
		return reply(404, ""), nil
	})
	s, ok := fetch(a).(Service)
	if !ok || s.Plan != "max" || s.AccountName != "claude@example.com" || len(s.Limits) != 1 || s.Tickets == nil || s.Tickets.Usable != 1 {
		t.Fatalf("%+v", fetch(a))
	}
	if out, _ := json.Marshal(s); strings.Contains(string(out), "UUID") || strings.Contains(string(out), "NEW") {
		t.Fatalf("leak: %s", out)
	}
	b, _ := os.ReadFile(filepath.Join(a.Dir, ".credentials.json"))
	fi, _ := os.Stat(filepath.Join(a.Dir, ".credentials.json"))
	if !strings.Contains(string(b), `"R2"`) || fi.Mode().Perm() != 0o600 {
		t.Fatalf("rotation not persisted: %s %v", b, fi.Mode())
	}
}

func TestOpencodeAndCursorSamples(t *testing.T) {
	_, a := account(t, "opencode")
	os.MkdirAll(filepath.Join(a.Dir, "opencode"), 0o700)
	os.WriteFile(filepath.Join(a.Dir, "opencode", "auth.json"), []byte(`{"opencode-go":{"key":"K"}}`), 0o600)
	fakeNet(t, func(*http.Request) (*http.Response, error) {
		return reply(200, `{"usage":{"rolling":{"percent":10,"resetsAt":"2026-12-01T00:00:00Z"},"weekly":{"percent":20,"resetsAt":"2026-12-02T00:00:00Z"}}}`), nil
	})
	if s, ok := fetch(a).(Service); !ok || len(s.Limits) != 2 || s.Limits[1].Used != 20 {
		t.Fatalf("opencode %+v", fetch(a))
	}

	_, c := account(t, "cursor")
	jwt := "e30." + base64.RawURLEncoding.EncodeToString([]byte(`{"exp":4102444800,"email":"cursor@example.com"}`)) + ".sig"
	os.WriteFile(filepath.Join(c.Dir, "token"), []byte("user_1::"+jwt), 0o600)
	fakeNet(t, func(r *http.Request) (*http.Response, error) {
		if !strings.HasPrefix(r.Header.Get("Cookie"), "WorkosCursorSessionToken=user_1%3A%3A") {
			t.Errorf("cookie %q", r.Header.Get("Cookie"))
		}
		return reply(200, `{"membershipType":"pro","billingCycleEnd":"2026-12-01T00:00:00Z","individualUsage":{"plan":{"totalPercentUsed":42}}}`), nil
	})
	if s, ok := fetch(c).(Service); !ok || s.Plan != "pro" || s.AccountName != "cursor@example.com" || len(s.Limits) != 1 || s.Limits[0].Used != 42 {
		t.Fatalf("cursor %+v", fetch(c))
	}
}

func TestEmptyReportRejected(t *testing.T) {
	_, a := account(t, "grok")
	os.WriteFile(filepath.Join(a.Dir, "auth.json"), []byte(`{"https://auth.x.ai::x":{"key":"K"}}`), 0o600)
	fakeNet(t, func(*http.Request) (*http.Response, error) { return reply(200, `{"config":{}}`), nil })
	if f, ok := fetch(a).(failure); !ok || f.Err != "usage report empty or invalid" {
		t.Fatalf("%+v", fetch(a))
	}
}

func TestNoRedirectFollowed(t *testing.T) {
	hits := 0
	fakeNet(t, func(r *http.Request) (*http.Response, error) {
		hits++
		return reply(307, "", "Location", "https://evil.example/"), nil
	})
	if err := postJSON("https://platform.claude.com/x", map[string]string{"refresh_token": "R"}, &struct{}{}); err == nil || hits != 1 {
		t.Fatalf("hits=%d err=%v", hits, err)
	}
}

func TestSafeFileAccess(t *testing.T) {
	_, a := account(t, "cursor")
	secret := filepath.Join(t.TempDir(), "secret")
	os.WriteFile(secret, []byte("x"), 0o600)
	os.Symlink(secret, filepath.Join(a.Dir, "token"))
	if _, err := readInside(a.Dir, "token"); err == nil {
		t.Fatal("symlinked file read")
	}
	if err := writeInside(a.Dir, "../escape", nil); err == nil {
		t.Fatal("escape write")
	}
	if err := writeInside(a.Dir, "token", []byte("new")); err != nil {
		t.Fatal(err)
	}
	if b, _ := os.ReadFile(secret); string(b) != "x" {
		t.Fatal("write followed symlink")
	}
	os.WriteFile(filepath.Join(a.Dir, "big"), make([]byte, maxCredFile+1), 0o600)
	if _, err := readInside(a.Dir, "big"); err == nil {
		t.Fatal("oversize read")
	}
}

func TestAccountRootSymlinkRejected(t *testing.T) {
	base := t.TempDir()
	official := filepath.Join(base, "herdr-official", "accounts")
	os.MkdirAll(filepath.Join(official, "grok-1"), 0o700)
	os.MkdirAll(filepath.Join(base, "herdrd", "usage"), 0o700)
	root := filepath.Join(base, "herdrd", "usage", "accounts")
	os.Symlink(official, root)
	if _, err := accountFor(root, filepath.Join(root, "grok-1"), "grok"); err == nil {
		t.Fatal("symlinked accounts root accepted")
	}
}

func TestKeychainUserSafe(t *testing.T) {
	t.Setenv("USER", "a'; delete-generic-password -s x")
	if keychainUser() != "claude-code-user" {
		t.Fatal("unsafe USER used")
	}
	t.Setenv("USER", "good.user-1")
	if keychainUser() != "good.user-1" {
		t.Fatal("safe USER rejected")
	}
}
