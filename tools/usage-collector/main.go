// Command herdrd-usage-collector is the private quota collector for the herdr
// fork: `fork-usage-v1 <link|fetch|unlink> <provider>`, run with cwd set to one
// fork-owned account directory. It never reads default logins or the official
// herdr plugin config, never handles Codex, and leaves caching and scheduling
// to the caller.
package main

import (
	"bufio"
	"context"
	"encoding/json"
	"errors"
	"fmt"
	"io"
	"math"
	"os"
	"os/exec"
	"path/filepath"
	"regexp"
	"slices"
	"strings"
	"time"
)

const (
	contractArg  = "fork-usage-v1"
	exitContract = 2
	fetchBudget  = 90 * time.Second
	keychainWait = 10 * time.Second
	maxCookie    = 64 << 10
	linkedMarker = "linked"
)

// Codex is absent on purpose: it stays on the native path.
var supported = []string{"claude", "opencode", "cursor", "grok", "antigravity"}

var accountDirName = regexp.MustCompile(`^([a-z]+)-[0-9]+$`)

// Auth overrides scrubbed from a link so credentials land in the fork dir.
var inheritedAuth = []string{
	"CLAUDE_CODE_OAUTH_TOKEN", "ANTHROPIC_API_KEY", "ANTHROPIC_AUTH_TOKEN", "CLAUDE_CONFIG_DIR",
	"OPENCODE_CONFIG", "OPENCODE_CONFIG_DIR", "OPENCODE_API_KEY",
	"GROK_HOME", "GROK_API_KEY", "XAI_API_KEY",
}

func main() {
	os.Exit(run(os.Args[1:], os.Stdin, os.Stdout, os.Stderr))
}

// accountsRoot is <XDG_CONFIG_HOME or ~/.config>/herdrd/usage/accounts.
func accountsRoot() (string, error) {
	base := os.Getenv("XDG_CONFIG_HOME")
	if base == "" {
		home, err := os.UserHomeDir()
		if err != nil || home == "" {
			return "", errors.New("no config root")
		}
		base = filepath.Join(home, ".config")
	}
	if !filepath.IsAbs(base) {
		return "", errors.New("XDG_CONFIG_HOME must be absolute")
	}
	return filepath.Join(base, "herdrd", "usage", "accounts"), nil
}

// accountFor requires wd to be exactly <root>/<provider>-N, a real directory.
func accountFor(root, wd, provider string) (Account, error) {
	if !slices.Contains(supported, provider) {
		return Account{}, errors.New("unsupported provider")
	}
	if !filepath.IsAbs(wd) || filepath.Clean(wd) != wd {
		return Account{}, errors.New("account directory must be a clean absolute path")
	}
	if m := accountDirName.FindStringSubmatch(filepath.Base(wd)); m == nil || m[1] != provider {
		return Account{}, errors.New("account directory does not match provider")
	}
	// herdrd, usage, accounts and the account itself must be real directories, so no
	// symlink can steer reads or writes into another tree (e.g. the official plugin dir).
	for p := wd; p != filepath.Dir(filepath.Dir(filepath.Dir(root))); p = filepath.Dir(p) {
		if fi, err := os.Lstat(p); err != nil || !fi.IsDir() {
			return Account{}, errors.New("account path contains a symlink or non-directory")
		}
		if p == filepath.Dir(p) {
			break
		}
	}
	realWD, err1 := filepath.EvalSymlinks(wd)
	realRoot, err2 := filepath.EvalSymlinks(root)
	if err1 != nil || err2 != nil || filepath.Dir(realWD) != realRoot || filepath.Base(realWD) != filepath.Base(wd) {
		return Account{}, errors.New("account directory is outside the fork usage accounts root")
	}
	return Account{ID: filepath.Base(wd), Provider: provider, Dir: wd}, nil
}

func run(args []string, in *os.File, stdout, stderr io.Writer) int {
	fail := func(msg string) int { fmt.Fprintln(stderr, "herdrd-usage-collector: "+msg); return exitContract }
	if len(args) != 3 || args[0] != contractArg {
		return fail("usage: fork-usage-v1 <link|fetch|unlink> <provider>")
	}
	root, err := accountsRoot()
	if err != nil {
		return fail(err.Error())
	}
	wd, err := os.Getwd()
	if err != nil {
		return fail("cannot read working directory")
	}
	a, err := accountFor(root, wd, args[2])
	if err != nil {
		return fail(err.Error())
	}
	switch args[1] {
	case "link":
		if err := link(a, in, stderr); err != nil {
			return fail(err.Error())
		}
	case "unlink":
		if err := unlink(a); err != nil {
			return fail("could not remove fork credentials")
		}
	case "fetch":
		time.AfterFunc(fetchBudget, func() { fmt.Fprintln(stderr, "herdrd-usage-collector: timed out"); os.Exit(3) })
		json.NewEncoder(stdout).Encode(fetch(a))
	default:
		return fail("unknown command")
	}
	return 0
}

// unlink only removes what lives outside the directory; the caller removes the directory.
func unlink(a Account) error {
	if a.Provider != "claude" {
		return nil
	}
	ctx, cancel := context.WithTimeout(context.Background(), keychainWait)
	defer cancel()
	err := exec.CommandContext(ctx, "security", "delete-generic-password", "-s", claudeService(a.Dir), "-a", keychainUser()).Run()
	var exit *exec.ExitError
	if errors.As(err, &exit) && exit.ExitCode() == 44 { // errSecItemNotFound
		return nil
	}
	return err
}

func linked(a Account) bool {
	if a.Provider == "antigravity" {
		_, err := os.Stat(filepath.Join(a.Dir, linkedMarker))
		return err == nil
	}
	return providers[a.Provider].creds(a.Dir) == nil
}

type failure struct {
	Err        string `json:"err"`
	RetryAfter int    `json:"retry_after_seconds"`
}

// fetch returns a Service on success or a failure with a fixed message; raw
// errors can echo URLs or tokens, so they never leave this function.
func fetch(a Account) any {
	p := providers[a.Provider]
	if !linked(a) {
		return failure{"account not linked", 3600}
	}
	s, err := p.fetch(a)
	if err == nil {
		if !validReport(s) {
			return failure{"usage report empty or invalid", 60}
		}
		return Service{Plan: s.Plan, AccountName: displayEmail(s.AccountName), Limits: s.Limits, Tickets: s.Tickets, FetchedAt: time.Now()}
	}
	var he *httpError
	switch {
	case errors.As(err, &he) && he.status == 429:
		return failure{"rate limited", int(max(he.retryAfter, p.ttl) / time.Second)}
	case errors.As(err, &he):
		return failure{fmt.Sprintf("provider returned HTTP %d", he.status), 60}
	case errors.Is(err, errRelogin):
		return failure{"login expired, link the account again", 3600}
	}
	return failure{"usage unavailable", 60}
}

// validReport keeps an empty or nonsensical response from overwriting the caller's cache.
func validReport(s Service) bool {
	for _, l := range s.Limits {
		if l.Name == "" || math.IsNaN(l.Used) || math.IsInf(l.Used, 0) || l.Used < 0 {
			return false
		}
	}
	return len(s.Limits) > 0
}

func link(a Account, in *os.File, stderr io.Writer) error {
	switch a.Provider {
	case "cursor":
		tok, err := readSecret(in, stderr, "Cursor session cookie (input hidden): ")
		if err != nil {
			return err
		}
		if _, err := cursorSessionToken(tok); err != nil {
			return errors.New("unrecognized Cursor cookie")
		}
		return writeInside(a.Dir, "token", []byte(tok))
	case "antigravity":
		return linkAntigravity(a)
	}
	cmd := providers[a.Provider].login(a.Dir)
	// The provider's own dir variable is the last entry; everything before it is inherited.
	own := cmd.Env[len(cmd.Env)-1]
	cmd.Env = append(scrubEnv(cmd.Env[:len(cmd.Env)-1]), own)
	cmd.Dir = a.Dir
	cmd.Stdin, cmd.Stdout, cmd.Stderr = in, stderr, stderr
	if err := cmd.Run(); err != nil {
		return errors.New("provider login failed")
	}
	if providers[a.Provider].creds(a.Dir) != nil {
		return errors.New("login finished without credentials")
	}
	return nil
}

func scrubEnv(env []string) []string {
	return slices.DeleteFunc(slices.Clone(env), func(kv string) bool {
		name, _, _ := strings.Cut(kv, "=")
		return slices.Contains(inheritedAuth, name)
	})
}

// readSecret reads one cookie: no-echo from a terminal, else from a stdin
// pipe. Never argv.
func readSecret(in *os.File, stderr io.Writer, prompt string) (string, error) {
	if fi, err := in.Stat(); err == nil && fi.Mode()&os.ModeCharDevice != 0 {
		fmt.Fprint(stderr, prompt)
		off := exec.Command("stty", "-echo")
		off.Stdin = in
		if off.Run() != nil {
			return "", errors.New("cannot disable terminal echo")
		}
		defer func() {
			on := exec.Command("stty", "echo")
			on.Stdin = in
			on.Run()
			fmt.Fprintln(stderr)
		}()
	}
	return readLine(in)
}

func readLine(r io.Reader) (string, error) {
	line, err := bufio.NewReaderSize(io.LimitReader(r, maxCookie), 4096).ReadString('\n')
	if err != nil && err != io.EOF {
		return "", errors.New("cannot read cookie")
	}
	return strings.TrimSpace(line), nil
}

// linkAntigravity records the explicit opt-in. Fetch then uses whichever agy
// account is signed in now; only one such link may exist per accounts root.
func linkAntigravity(a Account) error {
	others, _ := filepath.Glob(filepath.Join(filepath.Dir(a.Dir), "antigravity-*", linkedMarker))
	for _, o := range others {
		if filepath.Dir(o) != a.Dir {
			return errors.New("another Antigravity account is already linked")
		}
	}
	if _, err := fetchAntigravity(); err != nil {
		return errors.New("Antigravity usage unavailable; sign in with agy first")
	}
	return writeInside(a.Dir, linkedMarker, nil)
}
