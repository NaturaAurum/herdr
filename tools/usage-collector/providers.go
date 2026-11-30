package main

import (
	"bytes"
	"context"
	"crypto/sha256"
	"encoding/base64"
	"encoding/hex"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"net/http"
	"net/mail"
	"net/url"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strconv"
	"strings"
	"syscall"
	"time"
)

// Account is one fork-owned account directory. Dir is always set.
type Account struct {
	ID, Provider, Dir string
}

type Limit struct {
	Name     string    `json:"name"`
	Used     float64   `json:"used"`
	ResetsAt time.Time `json:"resets_at,omitzero"`
}

// Tickets is the read-only reset inventory; nothing here ever spends one.
type Tickets struct {
	Count   int         `json:"available_count"`
	Usable  int         `json:"applicable_available_count"`
	Expires []time.Time `json:"expires,omitempty"` // soonest first
}

// Service is the shared Service-shaped JSON. AccountName is the only identity
// it can carry: a validated email for display, never an ID or token.
type Service struct {
	Plan        string    `json:"plan,omitempty"`
	AccountName string    `json:"account_name,omitempty"`
	Limits      []Limit   `json:"limits,omitempty"`
	Tickets     *Tickets  `json:"tickets,omitempty"`
	FetchedAt   time.Time `json:"fetched_at"`
	RetryUntil  time.Time `json:"retry_until"`
	Err         string    `json:"err,omitempty"`
}

// displayEmail returns s only when it is a bare, bounded email address.
func displayEmail(s string) string {
	if len(s) > 254 || strings.ContainsAny(s, " \t\r\n<>,;\"") {
		return ""
	}
	if a, err := mail.ParseAddress(s); err != nil || a.Address != s {
		return ""
	}
	return s
}

// claudeEmail reads oauthAccount.emailAddress from the account dir's own
// .claude.json; there is no default-profile fallback.
func claudeEmail(dir string) string {
	b, err := readInside(dir, ".claude.json")
	if err != nil {
		return ""
	}
	var r struct {
		OAuthAccount struct {
			EmailAddress string `json:"emailAddress"`
		} `json:"oauthAccount"`
	}
	if json.Unmarshal(b, &r) != nil {
		return ""
	}
	return displayEmail(r.OAuthAccount.EmailAddress)
}

type provider struct {
	ttl   time.Duration
	creds func(dir string) error
	fetch func(Account) (Service, error)
	login func(dir string) *exec.Cmd // nil: no CLI login
}

var providers = map[string]provider{
	"claude": {ttl: 5 * time.Minute,
		creds: func(dir string) error { _, err := readClaudeCreds(dir); return err },
		fetch: fetchClaude,
		login: func(dir string) *exec.Cmd { return envCmd("CLAUDE_CONFIG_DIR="+dir, "claude", "auth", "login") }},
	"opencode": {ttl: time.Minute,
		creds: func(dir string) error { _, err := opencodeKey(dir); return err },
		fetch: fetchOpencode,
		login: func(dir string) *exec.Cmd { return envCmd("XDG_DATA_HOME="+dir, "opencode", "auth", "login") }},
	"cursor": {ttl: 5 * time.Minute,
		creds: func(dir string) error { _, err := cursorCookie(dir); return err },
		fetch: fetchCursor},
	"grok": {ttl: 5 * time.Minute,
		creds: func(dir string) error { _, err := grokAuth(dir); return err },
		fetch: fetchGrok,
		login: func(dir string) *exec.Cmd { return envCmd("GROK_HOME="+dir, "grok", "login") }},
	"antigravity": {ttl: 5 * time.Minute,
		creds: func(string) error { _, err := antigravityCLI(); return err },
		fetch: func(Account) (Service, error) { return fetchAntigravity() }},
}

// envCmd puts the provider's own dir variable last; link relies on that.
func envCmd(env, name string, args ...string) *exec.Cmd {
	c := exec.Command(name, args...)
	c.Env = append(os.Environ(), env)
	return c
}

// ---- Safe file access inside an account dir ----

const maxCredFile = 1 << 20

// readInside reads dir/rel... without following symlinks, only regular files,
// capped at maxCredFile.
func readInside(dir string, rel ...string) ([]byte, error) {
	p := dir
	for _, r := range rel[:len(rel)-1] {
		p = filepath.Join(p, r)
		if fi, err := os.Lstat(p); err != nil || !fi.IsDir() {
			return nil, errors.New("unsafe path")
		}
	}
	f, err := os.OpenFile(filepath.Join(p, rel[len(rel)-1]), os.O_RDONLY|syscall.O_NOFOLLOW, 0)
	if err != nil {
		return nil, err
	}
	defer f.Close()
	if fi, err := f.Stat(); err != nil || !fi.Mode().IsRegular() || fi.Size() > maxCredFile {
		return nil, errors.New("unsafe file")
	}
	return io.ReadAll(io.LimitReader(f, maxCredFile))
}

// writeInside atomically replaces dir/name (0600). dir must be a real directory
// and name a bare file name, so nothing can escape the account.
func writeInside(dir, name string, data []byte) error {
	if name != filepath.Base(name) || name == "." || name == ".." {
		return errors.New("unsafe path")
	}
	if fi, err := os.Lstat(dir); err != nil || !fi.IsDir() {
		return errors.New("unsafe path")
	}
	f, err := os.CreateTemp(dir, ".tmp-*") // created 0600
	if err != nil {
		return err
	}
	_, err = f.Write(data)
	if cerr := f.Close(); err == nil {
		err = cerr
	}
	if err == nil {
		err = os.Rename(f.Name(), filepath.Join(dir, name))
	}
	if err != nil {
		os.Remove(f.Name())
	}
	return err
}

// ---- HTTP ----

type httpError struct {
	status     int
	retryAfter time.Duration
}

func (e *httpError) Error() string { return "HTTP " + strconv.Itoa(e.status) }

var errRelogin = errors.New("login expired")

// Redirects are never followed: the OAuth POST carries a refresh token.
var client = &http.Client{
	Timeout:       15 * time.Second,
	CheckRedirect: func(*http.Request, []*http.Request) error { return http.ErrUseLastResponse },
}

// retryAfter parses delta-seconds or an HTTP date; unparsable means 0.
func retryAfter(v string, now time.Time) time.Duration {
	if n, err := strconv.Atoi(v); err == nil {
		return max(0, time.Duration(n)*time.Second)
	}
	if t, err := http.ParseTime(v); err == nil {
		return max(0, t.Sub(now))
	}
	return 0
}

func getJSON(req *http.Request, v any) error {
	resp, err := client.Do(req)
	if err != nil {
		return err
	}
	defer resp.Body.Close()
	body, _ := io.ReadAll(io.LimitReader(resp.Body, 4<<20))
	if resp.StatusCode == http.StatusUnauthorized {
		return errRelogin
	}
	if resp.StatusCode != http.StatusOK {
		return &httpError{resp.StatusCode, retryAfter(resp.Header.Get("Retry-After"), time.Now())}
	}
	return json.Unmarshal(body, v)
}

func postJSON(url string, in, out any) error {
	b, _ := json.Marshal(in)
	req, _ := http.NewRequest("POST", url, bytes.NewReader(b))
	req.Header.Set("Content-Type", "application/json")
	return getJSON(req, out)
}

func jwtClaims(tok string, v any) {
	if parts := strings.Split(tok, "."); len(parts) == 3 {
		b, _ := base64.RawURLEncoding.DecodeString(parts[1])
		json.Unmarshal(b, v)
	}
}

func jwtExpired(tok string) bool {
	var claims struct {
		Exp int64 `json:"exp"`
	}
	jwtClaims(tok, &claims)
	return claims.Exp > 0 && time.Now().Add(time.Minute).After(time.Unix(claims.Exp, 0))
}

func parseFloat(raw json.RawMessage) (float64, bool) {
	f, err := strconv.ParseFloat(strings.Trim(string(raw), `"`), 64)
	return f, err == nil
}

func windowName(minutes int) string {
	switch {
	case minutes == 10080:
		return "Weekly"
	case minutes%1440 == 0:
		return fmt.Sprintf("%dd", minutes/1440)
	case minutes%60 == 0:
		return fmt.Sprintf("%dh", minutes/60)
	}
	return fmt.Sprintf("%dm", minutes)
}

// ---- Claude ----

const claudeClientID = "9d1c250a-e61b-44d9-88ed-5944d1962f5e"

// claudeService mirrors Claude Code's keychain naming for a non-default
// CLAUDE_CONFIG_DIR: the first 8 hex chars of its sha256 are appended.
func claudeService(dir string) string {
	h := sha256.Sum256([]byte(dir))
	return "Claude Code-credentials-" + hex.EncodeToString(h[:])[:8]
}

var safeUser = regexp.MustCompile(`^[A-Za-z0-9._-]{1,64}$`)

// keychainUser is interpolated into a `security -i` command line, so only a
// conservative username is accepted; anything else falls back to Claude Code's default.
func keychainUser() string {
	if u := os.Getenv("USER"); safeUser.MatchString(u) {
		return u
	}
	return "claude-code-user"
}

type claudeCreds struct {
	raw     map[string]any
	oauth   map[string]any
	fromKey bool
}

func (c claudeCreds) str(k string) string { s, _ := c.oauth[k].(string); return s }

func readClaudeCreds(dir string) (claudeCreds, error) {
	c := claudeCreds{fromKey: true}
	ctx, cancel := context.WithTimeout(context.Background(), keychainWait)
	defer cancel()
	b, err := exec.CommandContext(ctx, "security", "find-generic-password", "-s", claudeService(dir), "-a", keychainUser(), "-w").Output()
	if err != nil {
		c.fromKey = false
		if b, err = readInside(dir, ".credentials.json"); err != nil {
			return c, errors.New("not logged in")
		}
	}
	d := json.NewDecoder(bytes.NewReader(b))
	d.UseNumber()
	if err := d.Decode(&c.raw); err != nil {
		return c, errors.New("unreadable credentials")
	}
	c.oauth, _ = c.raw["claudeAiOauth"].(map[string]any)
	if c.oauth == nil || c.str("accessToken") == "" {
		return c, errors.New("not logged in")
	}
	return c, nil
}

func (c claudeCreds) expired() bool {
	n, _ := c.oauth["expiresAt"].(json.Number)
	ms, _ := n.Int64()
	return ms > 0 && time.Now().Add(time.Minute).After(time.UnixMilli(ms))
}

func writeClaudeCreds(dir string, c claudeCreds) error {
	b, _ := json.Marshal(c.raw)
	if !c.fromKey {
		return writeInside(dir, ".credentials.json", b)
	}
	ctx, cancel := context.WithTimeout(context.Background(), keychainWait)
	defer cancel()
	// `security -i` reads the command from stdin so the secret stays out of argv.
	cmd := exec.CommandContext(ctx, "security", "-i")
	cmd.Stdin = strings.NewReader(fmt.Sprintf("add-generic-password -U -a %s -s '%s' -X %s\n",
		keychainUser(), claudeService(dir), hex.EncodeToString(b)))
	return cmd.Run()
}

func refreshClaude(dir string, c claudeCreds) error {
	var r struct {
		AccessToken    string `json:"access_token"`
		RefreshToken   string `json:"refresh_token"`
		ExpiresIn      int64  `json:"expires_in"`
		RefreshExpires int64  `json:"refresh_token_expires_in"`
	}
	body := map[string]string{
		"grant_type": "refresh_token", "refresh_token": c.str("refreshToken"), "client_id": claudeClientID,
	}
	if sc, ok := c.oauth["scopes"].([]any); ok {
		var ss []string
		for _, x := range sc {
			if x, ok := x.(string); ok {
				ss = append(ss, x)
			}
		}
		body["scope"] = strings.Join(ss, " ")
	}
	if err := postJSON("https://platform.claude.com/v1/oauth/token", body, &r); err != nil || r.AccessToken == "" {
		return errRelogin
	}
	now := time.Now()
	c.oauth["accessToken"] = r.AccessToken
	if r.RefreshToken != "" {
		c.oauth["refreshToken"] = r.RefreshToken
	}
	c.oauth["expiresAt"] = now.Add(time.Duration(r.ExpiresIn) * time.Second).UnixMilli()
	if r.RefreshExpires > 0 {
		c.oauth["refreshTokenExpiresAt"] = now.Add(time.Duration(r.RefreshExpires) * time.Second).UnixMilli()
	}
	if err := writeClaudeCreds(dir, c); err != nil {
		// The old refresh token is already spent, so this is a logout.
		return errRelogin
	}
	return nil
}

func fetchClaude(a Account) (Service, error) {
	c, err := readClaudeCreds(a.Dir)
	if err != nil {
		return Service{}, err
	}
	if c.expired() {
		if err := refreshClaude(a.Dir, c); err != nil {
			if c2, e := readClaudeCreds(a.Dir); e == nil && !c2.expired() {
				c = c2
			} else {
				return Service{}, err
			}
		}
	}
	req, _ := http.NewRequest("GET", "https://api.anthropic.com/api/oauth/usage?cedar_ember=1", nil)
	req.Header.Set("Authorization", "Bearer "+c.str("accessToken"))
	req.Header.Set("anthropic-beta", "oauth-2025-04-20")
	req.Header.Set("User-Agent", "claude-cli/2.1.322 (external, cli)")
	var body json.RawMessage
	if err := getJSON(req, &body); err != nil {
		return Service{}, err
	}
	s, err := parseClaude(body, time.Now())
	s.Plan = c.str("subscriptionType")
	s.AccountName = claudeEmail(a.Dir)
	return s, err
}

func parseClaude(body []byte, now time.Time) (Service, error) {
	type legacy struct {
		Utilization *float64  `json:"utilization"`
		ResetsAt    time.Time `json:"resets_at"`
	}
	var r struct {
		Limits []struct {
			Kind     string    `json:"kind"`
			Percent  float64   `json:"percent"`
			ResetsAt time.Time `json:"resets_at"`
			Scope    *struct {
				Model *struct {
					DisplayName string `json:"display_name"`
				} `json:"model"`
			} `json:"scope"`
		} `json:"limits"`
		FiveHour *legacy `json:"five_hour"`
		SevenDay *legacy `json:"seven_day"`
		Resets   *struct {
			Eligible bool `json:"eligible"`
			Grants   []struct {
				ResetsLeft int       `json:"resets_left"`
				StartsAt   time.Time `json:"starts_at"`
				EndsAt     time.Time `json:"ends_at"`
				Paused     bool      `json:"paused"`
				UsableNow  bool      `json:"usable_now"`
			} `json:"grants"`
		} `json:"cedar_ember"`
	}
	if err := json.Unmarshal(body, &r); err != nil {
		return Service{}, err
	}
	var s Service
	for _, l := range r.Limits {
		name := l.Kind
		switch l.Kind {
		case "session":
			name = "5h"
		case "weekly_all":
			name = "Weekly"
		case "weekly_scoped":
			name = "Weekly"
			if l.Scope != nil && l.Scope.Model != nil && l.Scope.Model.DisplayName != "" {
				name += " " + l.Scope.Model.DisplayName
			}
		}
		s.Limits = append(s.Limits, Limit{name, l.Percent, l.ResetsAt})
	}
	if len(s.Limits) == 0 { // older responses
		for _, w := range []struct {
			name string
			l    *legacy
		}{{"5h", r.FiveHour}, {"Weekly", r.SevenDay}} {
			if w.l != nil && w.l.Utilization != nil {
				s.Limits = append(s.Limits, Limit{w.name, *w.l.Utilization, w.l.ResetsAt})
			}
		}
	}
	if r.Resets != nil && r.Resets.Eligible {
		s.Tickets = &Tickets{}
		for _, g := range r.Resets.Grants {
			if g.ResetsLeft <= 0 || g.Paused || g.StartsAt.IsZero() || now.Before(g.StartsAt) || !now.Before(g.EndsAt) {
				continue
			}
			s.Tickets.Count += g.ResetsLeft
			if g.UsableNow {
				s.Tickets.Usable += g.ResetsLeft
			}
			s.Tickets.Expires = append(s.Tickets.Expires, g.EndsAt)
		}
		slices.SortFunc(s.Tickets.Expires, func(a, b time.Time) int { return a.Compare(b) })
	}
	return s, nil
}

// ---- OpenCode Go ----

func opencodeKey(dir string) (string, error) {
	var auth map[string]struct {
		Key string `json:"key"`
	}
	b, err := readInside(dir, "opencode", "auth.json")
	if err != nil || json.Unmarshal(b, &auth) != nil || auth["opencode-go"].Key == "" {
		return "", errors.New("no OpenCode Go API key")
	}
	return auth["opencode-go"].Key, nil
}

func fetchOpencode(a Account) (Service, error) {
	key, err := opencodeKey(a.Dir)
	if err != nil {
		return Service{}, err
	}
	req, _ := http.NewRequest("GET", "https://opencode.ai/zen/go/v1/usage", nil)
	req.Header.Set("Authorization", "Bearer "+key)
	var body json.RawMessage
	if err := getJSON(req, &body); err != nil {
		return Service{}, err
	}
	return parseOpencode(body)
}

func parseOpencode(body []byte) (Service, error) {
	type window struct {
		Percent  float64   `json:"percent"`
		ResetsAt time.Time `json:"resetsAt"`
	}
	var r struct {
		Usage struct{ Rolling, Weekly, Monthly *window } `json:"usage"`
	}
	if err := json.Unmarshal(body, &r); err != nil {
		return Service{}, err
	}
	var s Service
	for _, w := range []struct {
		name string
		w    *window
	}{{"5h", r.Usage.Rolling}, {"Weekly", r.Usage.Weekly}, {"Monthly", r.Usage.Monthly}} {
		if w.w != nil {
			s.Limits = append(s.Limits, Limit{w.name, w.w.Percent, w.w.ResetsAt})
		}
	}
	return s, nil
}

// ---- Cursor ----

// cursorCookie returns the cookie value from the explicitly linked token file.
// There is no default Cursor.app lookup.
func cursorCookie(dir string) (string, error) {
	b, err := readInside(dir, "token")
	if err != nil {
		return "", errors.New("no token")
	}
	return cursorSessionToken(strings.TrimSpace(string(b)))
}

// cursorSessionToken accepts "userId::jwt" (maybe URL-encoded) or a bare JWT.
func cursorSessionToken(tok string) (string, error) {
	tok = strings.TrimPrefix(tok, "WorkosCursorSessionToken=")
	if dec, err := url.QueryUnescape(tok); err == nil {
		tok = dec
	}
	if tok == "" {
		return "", errors.New("not signed in")
	}
	if strings.Contains(tok, "::") {
		return url.QueryEscape(tok), nil
	}
	var c struct {
		Sub string `json:"sub"`
	}
	jwtClaims(tok, &c)
	if c.Sub == "" {
		return "", errors.New("unrecognized Cursor token")
	}
	user := c.Sub[strings.LastIndex(c.Sub, "|")+1:]
	return url.QueryEscape(user + "::" + tok), nil
}

func fetchCursor(a Account) (Service, error) {
	cookie, err := cursorCookie(a.Dir)
	if err != nil {
		return Service{}, err
	}
	dec, _ := url.QueryUnescape(cookie)
	if jwtExpired(dec[strings.Index(dec, "::")+2:]) {
		return Service{}, errRelogin
	}
	req, _ := http.NewRequest("GET", "https://cursor.com/api/usage-summary", nil)
	req.Header.Set("Cookie", "WorkosCursorSessionToken="+cookie)
	req.Header.Set("Accept", "application/json")
	var body json.RawMessage
	if err := getJSON(req, &body); err != nil {
		return Service{}, err
	}
	s, err := parseCursor(body)
	var claims struct {
		Email string `json:"email"`
	}
	jwtClaims(dec[strings.Index(dec, "::")+2:], &claims)
	s.AccountName = displayEmail(claims.Email)
	return s, err
}

func parseCursor(body []byte) (Service, error) {
	var r struct {
		MembershipType  string    `json:"membershipType"`
		BillingCycleEnd time.Time `json:"billingCycleEnd"`
		IndividualUsage struct {
			Plan struct {
				Used             float64  `json:"used"`
				Limit            float64  `json:"limit"`
				TotalPercentUsed *float64 `json:"totalPercentUsed"`
			} `json:"plan"`
		} `json:"individualUsage"`
	}
	if err := json.Unmarshal(body, &r); err != nil {
		return Service{}, err
	}
	s := Service{Plan: r.MembershipType}
	p := r.IndividualUsage.Plan
	switch {
	case p.TotalPercentUsed != nil:
		s.Limits = []Limit{{"Monthly", *p.TotalPercentUsed, r.BillingCycleEnd}}
	case p.Limit > 0:
		s.Limits = []Limit{{"Monthly", p.Used / p.Limit * 100, r.BillingCycleEnd}}
	}
	return s, nil
}

// ---- Grok ----

type grokEntry struct {
	Key       string    `json:"key"`
	Email     string    `json:"email"`
	ExpiresAt time.Time `json:"expires_at"`
}

func grokAuth(dir string) (grokEntry, error) {
	var auth map[string]grokEntry
	b, err := readInside(dir, "auth.json")
	if err != nil || json.Unmarshal(b, &auth) != nil {
		return grokEntry{}, errors.New("not logged in")
	}
	var fallback grokEntry
	for k, e := range auth {
		switch {
		case strings.HasPrefix(k, "https://auth.x.ai::") && e.Key != "":
			return e, nil
		case strings.HasPrefix(k, "https://accounts.x.ai/sign-in") && e.Key != "":
			fallback = e
		}
	}
	if fallback.Key == "" {
		return fallback, errors.New("not logged in")
	}
	return fallback, nil
}

func fetchGrok(a Account) (Service, error) {
	e, err := grokAuth(a.Dir)
	if err != nil {
		return Service{}, err
	}
	// The grok CLI refreshes its own token; we only read it.
	if !e.ExpiresAt.IsZero() && e.ExpiresAt.Before(time.Now()) {
		return Service{}, errRelogin
	}
	req, _ := http.NewRequest("GET", "https://cli-chat-proxy.grok.com/v1/billing?format=credits", nil)
	req.Header.Set("Authorization", "Bearer "+e.Key)
	req.Header.Set("x-xai-token-auth", "xai-grok-cli")
	req.Header.Set("Accept", "application/json")
	var body json.RawMessage
	if err := getJSON(req, &body); err != nil {
		return Service{}, err
	}
	s, err := parseGrok(body)
	s.AccountName = displayEmail(e.Email)
	return s, err
}

func parseGrok(body []byte) (Service, error) {
	type val struct {
		Val json.RawMessage `json:"val"`
	}
	var r struct {
		Config struct {
			CreditUsagePercent json.RawMessage `json:"creditUsagePercent"`
			OnDemandUsed       val             `json:"onDemandUsed"`
			OnDemandCap        val             `json:"onDemandCap"`
			CurrentPeriod      struct {
				Start time.Time `json:"start"`
				End   time.Time `json:"end"`
			} `json:"currentPeriod"`
			BillingPeriodEnd time.Time `json:"billingPeriodEnd"`
		} `json:"config"`
	}
	if err := json.Unmarshal(body, &r); err != nil {
		return Service{}, err
	}
	c := r.Config
	used, ok := parseFloat(c.CreditUsagePercent)
	if !ok {
		u, ok1 := parseFloat(c.OnDemandUsed.Val)
		cp, ok2 := parseFloat(c.OnDemandCap.Val)
		if !ok1 || !ok2 || cp == 0 {
			return Service{}, nil // not reported yet this period; unknown, not 0%
		}
		used = u / cp * 100
	}
	end, name := c.CurrentPeriod.End, "Credits"
	if end.IsZero() {
		end = c.BillingPeriodEnd
	} else if !c.CurrentPeriod.Start.IsZero() {
		name = windowName(int(end.Sub(c.CurrentPeriod.Start).Minutes()))
	}
	return Service{Limits: []Limit{{name, used, end}}}, nil
}

// ---- Antigravity ----

func antigravityCLI() (string, error) {
	if path, err := exec.LookPath("agy"); err == nil {
		return path, nil
	}
	home, _ := os.UserHomeDir()
	for _, path := range []string{filepath.Join(home, ".local", "bin", "agy"), "/opt/homebrew/bin/agy", "/usr/local/bin/agy"} {
		if path, err := exec.LookPath(path); err == nil {
			return path, nil
		}
	}
	return "", errors.New("Antigravity CLI (agy) not found")
}

// fetchAntigravity reads the currently signed-in agy account. Callers must
// have an explicit link first.
func fetchAntigravity() (Service, error) {
	path, err := antigravityCLI()
	if err != nil {
		return Service{}, err
	}
	dir, err := os.MkdirTemp("", "usage-collector-agy-")
	if err != nil {
		return Service{}, err
	}
	defer os.RemoveAll(dir)

	// Run outside the workspace and prevent passive refreshes from opening sign-in.
	browser := filepath.Join(dir, "open")
	if err := os.Symlink("/usr/bin/false", browser); err != nil {
		return Service{}, err
	}
	ctx, cancel := context.WithTimeout(context.Background(), 15*time.Second)
	defer cancel()
	run := func(args ...string) ([]byte, error) {
		cmd := exec.CommandContext(ctx, path, args...)
		cmd.Dir = dir
		cmd.Env = append(cmd.Environ(), "AGY_CLI_DISABLE_AUTO_UPDATE=true", "BROWSER="+browser,
			"PATH="+dir+string(os.PathListSeparator)+os.Getenv("PATH"))
		cmd.SysProcAttr = &syscall.SysProcAttr{Setpgid: true}
		cmd.Cancel = func() error { return syscall.Kill(-cmd.Process.Pid, syscall.SIGKILL) }
		cmd.WaitDelay = time.Second
		return cmd.Output()
	}

	version, err := run("--version")
	if err != nil {
		return Service{}, errors.New("could not check Antigravity CLI version")
	}
	// Older versions could treat /usage as a model prompt in print mode.
	var major, minor, patch int
	if n, _ := fmt.Sscanf(string(version), "%d.%d.%d", &major, &minor, &patch); n != 3 ||
		major < 1 || major == 1 && (minor < 1 || minor == 1 && patch < 11) {
		return Service{}, errors.New("Antigravity CLI 1.1.11 or later required")
	}
	body, err := run("-p", "/usage", "--output-format", "json")
	if err != nil {
		return Service{}, errors.New("could not read Antigravity quota")
	}
	return parseAntigravity(body)
}

func parseAntigravity(body []byte) (Service, error) {
	var r struct {
		Status  string
		Command struct {
			Name string
			Data struct {
				Groups []struct {
					Name    string
					Buckets []struct {
						Window   string
						Disabled bool
						Left     *float64  `json:"remaining_fraction"`
						Reset    time.Time `json:"reset_time"`
					}
				}
			}
		}
	}
	if err := json.Unmarshal(body, &r); err != nil || r.Status != "SUCCESS" || r.Command.Name != "usage" {
		return Service{}, errors.New("no Antigravity usage report")
	}
	var s Service
	for _, group := range r.Command.Data.Groups {
		name := strings.TrimSpace(group.Name)
		switch name {
		case "":
			continue
		case "Gemini Models":
			name = "Gemini"
		case "Claude and GPT models":
			name = "Claude/GPT"
		}
		for _, b := range group.Buckets {
			if b.Disabled || b.Left == nil || *b.Left < 0 || *b.Left > 1 {
				continue
			}
			window := b.Window
			switch window {
			case "weekly":
				window = "1w"
			case "5h":
			default:
				continue
			}
			// agy uses the Unix epoch when this bucket has no reset time.
			if b.Reset.Equal(time.Unix(0, 0)) {
				b.Reset = time.Time{}
			}
			s.Limits = append(s.Limits, Limit{name + " " + window, 100 - *b.Left*100, b.Reset})
		}
	}
	if len(s.Limits) == 0 {
		return Service{}, errors.New("no measured Antigravity quota")
	}
	return s, nil
}
