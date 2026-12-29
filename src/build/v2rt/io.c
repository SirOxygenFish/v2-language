/* Input, and the text checks files share with it (INTERNALS 5.10, 6.5). */
#include "v2rt.h"

#include <errno.h>
#include <signal.h>
#include <stdio.h>
#include <stdlib.h>
#include <sys/stat.h>
#include <termios.h>
#include <unistd.h>

/* -- stdin, read through one buffer, which blocks share too ------------------------------------ */

static unsigned char in_first[65536], *in_buf = in_first;
static size_t in_cap = sizeof in_first, in_pos, in_len;
static off_t in_end = -1; /* where a file's position is behind in_buf, when v2_stdin_settle has put it back */

ssize_t v2_read_some(int fd, char *to, size_t room);

static int stdin_is_file(void) {
    struct stat st;
    return fstat(0, &st) == 0 && S_ISREG(st.st_mode);
}

/* Before a block or its program may read the descriptor itself: a file's position goes back to what is given out. What is
 * held stays, for when nobody does (stdin.rs). Whether the descriptor gives what comes next: not where a program that a
 * block started has read on from behind what is held, which then isn't what the file has there. */
int v2_stdin_settle(void) {
    off_t held = (off_t)(in_len - in_pos), at;
    if (held && in_end < 0 && stdin_is_file() && (at = lseek(0, -held, SEEK_CUR)) >= 0) {
        unsigned char there[512];
        size_t n = in_len - in_pos < sizeof there ? in_len - in_pos : sizeof there;
        if (pread(0, there, n, at) == (ssize_t)n && !memcmp(there, in_buf + in_pos, n)) in_end = at + held;
        else lseek(0, held, SEEK_CUR);
    }
    return !held || in_end >= 0;
}

static void in_resume(void) {
    if (in_end < 0) return;
    off_t held = (off_t)(in_len - in_pos);
    if (lseek(0, held, SEEK_CUR) != in_end) {
        /* Somebody has read it: what is there comes next. */
        lseek(0, -held, SEEK_CUR);
        in_pos = in_len;
    }
    in_end = -1;
}

/* In a copy that parallel() made: what is held isn't its own. Both share the file's position, so nothing seeks here. */
void v2_stdin_forget(void) {
    in_pos = in_len;
}

/* Whether there is some to give out, reading if all was: not at the end; *err set on a read error. */
static int in_some(int *err) {
    in_resume();
    if (in_pos < in_len) return 1;
    ssize_t n = v2_read_some(0, (char *)in_buf, sizeof in_first);
    if (n < 0 && errno != EBADF) *err = errno;
    if (n <= 0) return 0; /* (Not open for reading: nothing comes, as in a run.) */
    in_pos = 0;
    in_len = (size_t)n;
    return 1;
}

/* What input() holds and has not given out: at most `most` bytes of it, taken, their place in *p. read_file("/dev/stdin")
 * and blocks (V2Prog) take it first. */
size_t v2_stdin_take(size_t most, const uint8_t **p) {
    in_resume();
    size_t n = in_len - in_pos;
    if (n > most) n = most;
    *p = in_buf + in_pos;
    in_pos += n;
    return n;
}

/* n bytes that a block didn't use: they come next. */
void v2_stdin_give(const uint8_t *p, size_t n) {
    in_resume();
    size_t left = in_len - in_pos;
    if (n > in_pos) {
        unsigned char *to = n + left > in_cap ? v2_alloc(in_cap = n + left) : in_buf;
        memmove(to + n, in_buf + in_pos, left);
        if (to != in_buf && in_buf != in_first) free(in_buf);
        in_buf = to;
        in_pos = n;
        in_len = n + left;
    }
    memcpy(in_buf + (in_pos -= n), p, n);
}

/* -- what text that isn't UTF-8 is (5.10) ------------------------------------------------------ */

/* Where valid UTF-8 ends in p; *cut: the error is a character cut at the end (no bad byte). */
size_t v2_utf8_valid(const uint8_t *p, size_t n, int *cut) {
    size_t i = 0;
    *cut = 0;
    while (i < n) {
        uint8_t c = p[i];
        if (c < 0x80) {
            /* What ASCII follows, eight bytes at a time, up to the byte that isn't. */
            for (i++; i + 8 <= n && !(v2_word((const char *)p + i) & V2_HIGH);) i += 8;
            if (i + 8 <= n) i += (size_t)__builtin_ctzll(v2_word((const char *)p + i) & V2_HIGH) / 8;
            continue;
        }
        size_t len = (c & 0xE0) == 0xC0 ? 2 : (c & 0xF0) == 0xE0 ? 3 : (c & 0xF8) == 0xF0 ? 4 : 0;
        if (!len || (len == 2 && c < 0xC2) || c > 0xF4) return i;
        for (size_t k = 1; k < len; k++) {
            if (i + k >= n) {
                *cut = 1;
                return i;
            }
            uint8_t d = p[i + k];
            if ((d & 0xC0) != 0x80) return i;
            if (k == 1 && ((c == 0xE0 && d < 0xA0) || (c == 0xED && d >= 0xA0) || (c == 0xF0 && d < 0x90) || (c == 0xF4 && d >= 0x90))) return i;
        }
        i += len;
    }
    return n;
}

const char *v2_not_utf8_kind(const uint8_t *b, size_t n, int start) {
    if (start && n >= 4 && ((b[0] == 0xFF && b[1] == 0xFE && b[2] == 0 && b[3] == 0) || (b[0] == 0 && b[1] == 0 && b[2] == 0xFE && b[3] == 0xFF)))
        return "it is UTF-32 (what Out-File -Encoding utf32 writes)";
    if (start && n >= 2 && ((b[0] == 0xFF && b[1] == 0xFE) || (b[0] == 0xFE && b[1] == 0xFF)))
        return "it is UTF-16 (what Windows PowerShell's > and Out-File write)";
    if (memchr(b, 0, n < 8192 ? n : 8192)) return "it looks like binary data";
    return "it may be in an older encoding, such as Windows-1252";
}

/* UTF-8 up to a character cut at its end, as a log still being written is (5.10). */
int v2_cut_utf8(const uint8_t *good, size_t n, int cut) {
    if (!cut) return 0;
    if (n >= 3 && good[0] == 0xEF && good[1] == 0xBB && good[2] == 0xBF) return 1;
    int leads = 0;
    for (size_t i = 0; i < n; i++) leads += good[i] >= 0xC0;
    return leads >= 2;
}

const char *v2_code_page_way(void) {
    return "the code page of the Windows that saved it, as in @py(path) { open(path, encoding=\"cp1252\").read() }: cp1252 for Western European text, cp1250 Central European, cp1251 Cyrillic, cp1253 Greek, cp1254 Turkish, cp1255 Hebrew, cp1256 Arabic, gbk Chinese, cp932 or euc-jp Japanese";
}

/* -- echo off (5.10) ---------------------------------------------------------------------------- */

static struct termios echo_saved;
static volatile sig_atomic_t echo_off;

/* Whether input(echo: false) has the terminal's echo off: the stop path then puts the terminal
 * back whatever stdout is (6.5). */
int v2_echo_is_off(void) { return echo_off; }

static int background(void) {
    pid_t job = tcgetpgrp(0);
    return job != -1 && job != getpgrp();
}

static int echo_start(void) {
    /* A program with blocks: the runtime it carries turns echo off, as its Ctrl+C and Ctrl+Z paths
     * put the terminal back (6.5, 23.6). */
    if (V2_CARRY) return echo_off = v2_carried_echo(1);
    if (!isatty(0)) return 0;
    if (background()) {
        tcdrain(0);
        if (background()) return 0;
    }
    struct termios saved, quiet;
    if (tcgetattr(0, &saved) != 0) return 0;
    quiet = saved;
    quiet.c_lflag &= ~(tcflag_t)ECHO;
    echo_saved = saved;
    echo_off = 1;
    if (tcsetattr(0, TCSANOW, &quiet) != 0) {
        echo_off = 0;
        return 0;
    }
    return 1;
}

/* Echo on again; also before the program ends at a write's broken pipe (builtins.c). */
void v2_echo_back(void) {
    if (!echo_off) return;
    if (V2_CARRY) v2_carried_echo(0);
    else tcsetattr(0, TCSANOW, &echo_saved);
    echo_off = 0;
}

/* Ctrl+Z (6.5): the program exec runs stops with V2. parallel()'s copies get Ctrl+Z too, not SIGSTOP:
 * each stops what it started, then itself. While input(echo: false) waits, the terminal first gets
 * back the settings it had, so the shell shows what is typed while V2 is stopped; once V2 goes on as
 * the foreground job, echo goes off again. Gone on in the background, V2 waits for the foreground
 * first (tcdrain stops it with SIGTTOU, as its read would be by SIGTTIN). */
extern volatile pid_t v2_exec_group;
extern volatile pid_t *v2_copy_pids;
extern volatile int v2_copy_count;

/* `sig` to parallel()'s live copies (parallel.c). */
static void signal_copies(int sig) {
    for (int k = 0; k < v2_copy_count; k++)
        if (v2_copy_pids[k] > 0) kill(v2_copy_pids[k], sig);
}

/* Stops the program until SIGCONT, as a Ctrl+Z that nothing handles does: not at all in a group that no shell could
 * continue (`ssh -t HOST ./a`), where SIGSTOP would be for good. */
static void stop_here(void) {
    struct sigaction ours, plain;
    sigset_t tstp;
    memset(&plain, 0, sizeof plain);
    plain.sa_handler = SIG_DFL;
    sigemptyset(&tstp);
    sigaddset(&tstp, SIGTSTP);
    sigaction(SIGTSTP, &plain, &ours);
    raise(SIGTSTP);
    pthread_sigmask(SIG_UNBLOCK, &tstp, NULL); /* it comes now: blocked while its handler runs */
    pthread_sigmask(SIG_BLOCK, &tstp, NULL);
    sigaction(SIGTSTP, &ours, NULL);
}

static void on_tstp(int sig) {
    (void)sig;
    int saved_errno = errno;
    pid_t g = v2_exec_group;
    if (g > 0) kill(-g, SIGSTOP);
    signal_copies(SIGTSTP);
    int off = echo_off;
    if (off && !background()) tcsetattr(0, TCSANOW, &echo_saved);
    stop_here();
    if (off) {
        if (background()) tcdrain(0);
        if (!background()) {
            struct termios quiet = echo_saved;
            quiet.c_lflag &= ~(tcflag_t)ECHO;
            tcsetattr(0, TCSANOW, &quiet);
        }
    }
    if (g > 0) kill(-g, SIGCONT);
    signal_copies(SIGCONT);
    errno = saved_errno;
}

/* A Ctrl+Z ignored when the program starts stays ignored. */
void v2_catch_tstp(void) {
    struct sigaction old, a;
    if (sigaction(SIGTSTP, NULL, &old) == 0 && old.sa_handler == SIG_IGN) return;
    memset(&a, 0, sizeof a);
    a.sa_handler = on_tstp;
    sigemptyset(&a.sa_mask);
    sigaction(SIGTSTP, &a, NULL);
}

/* -- input() ------------------------------------------------------------------------------------- */

static unsigned nulls_in_a_row;
static uint64_t lines_read;

int v2b_input(V *a, int site, V *out) {
    if (a[1].t != T_BOOL) return v2_fail("TypeError", "input() argument 'echo' must be a bool, got %s", v2_type_name(a[1]));
    int echo = (int)a[1].i;
    V p = a[0];
    v2_inc(p);
    V prompt;
    if (v2_str_of(&p, site, &prompt)) return 1;
    int quiet = echo ? 0 : echo_start();
    Str *ps = (Str *)prompt.o;
    int failed = v2_out_now(ps->p, ps->len);
    v2_rel(&prompt);
    if (failed) {
        /* echo back on before it is reported */
        if (quiet) v2_echo_back();
        return 1;
    }
    Buf line = {0};
    int err = 0, got = 0;
    while (in_some(&err)) {
        const unsigned char *from = in_buf + in_pos, *end = memchr(from, '\n', in_len - in_pos);
        size_t n = end ? (size_t)(end + 1 - from) : in_len - in_pos;
        v2_buf_add(&line, (const char *)from, n);
        in_pos += n;
        got = 1;
        if (end) break;
    }
    /* Ctrl+C on `producer | program` stops the producer too: its closed pipe isn't the input's end (6.5). */
    V2_STOP_POINT();
    if (quiet) {
        v2_echo_back();
        /* The terminal didn't show the Enter that ended the line. */
        if (got && !err && v2_out("\n", 1)) {
            free(line.p);
            return 1;
        }
    }
    if (err) {
        free(line.p);
        return v2_fail("IOError", "cannot read from stdin: %s", v2_strerror(err));
    }
    if (!got) {
        free(line.p);
        if (++nulls_in_a_row >= 1000)
            return v2_fail_hint("IOError", "check for null and stop, as in let line = input(); if line == null { break }", "the input has ended, and input() has given null 1000 times in a row");
        v2_put(out, V2_NULLV);
        return 0;
    }
    nulls_in_a_row = 0;
    if (line.len && line.p[line.len - 1] == '\n') {
        line.len--;
        if (line.len && line.p[line.len - 1] == '\r') line.len--;
    }
    uint64_t n = ++lines_read;
    size_t start = 0;
    while (n == 1 && line.len - start >= 3 && (unsigned char)line.p[start] == 0xEF && (unsigned char)line.p[start + 1] == 0xBB && (unsigned char)line.p[start + 2] == 0xBF) start += 3;
    const uint8_t *b = (const uint8_t *)(line.p ? line.p : "") + start;
    size_t len = line.len - start;
    int cut;
    size_t ok = v2_utf8_valid(b, len, &cut);
    if (ok < len) {
        const char *kind = v2_not_utf8_kind(b, len, n == 1);
        int r;
        if (strstr(kind, "Windows-1252") && v2_cut_utf8(b, ok, cut)) {
            r = v2_fail("IOError", "input line %llu is UTF-8 but ends inside a character: send whole characters", (unsigned long long)n);
        } else if (stdin_is_file()) {
            Buf h = {0};
            v2_buf_fmt(&h, "the file sent as input isn't UTF-8: save it as UTF-8, or read it in a @py block with %s", v2_code_page_way());
            r = v2_fail_hint("IOError", h.p, "input line %llu is not valid UTF-8: %s: send UTF-8 text", (unsigned long long)n, kind);
            free(h.p);
        } else {
            r = v2_fail("IOError", "input line %llu is not valid UTF-8: %s: send UTF-8 text", (unsigned long long)n, kind);
        }
        free(line.p);
        return r;
    }
    v2_put(out, v2_str(v2_str_new((const char *)b, len)));
    free(line.p);
    return 0;
}
