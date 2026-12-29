#include "tsnx_moonlight.h"

#include <arpa/inet.h>
#include <errno.h>
#include <fcntl.h>
#include <netdb.h>
#include <netinet/in.h>
#include <poll.h>
#include <stdarg.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <sys/socket.h>
#include <sys/stat.h>
#include <unistd.h>

#include <algorithm>
#include <atomic>
#include <memory>
#include <mutex>
#include <string>

#include <switch.h>

#include "qrcodegen.h"
#include "runtime.hpp"
#include "vsock.hpp"

extern "C" void moonlightPlatformRandom(uint8_t *out, size_t bytes);
extern "C" void moonlightPlatformLog(const uint8_t *message, size_t bytes);

extern "C" void tsnx_platform_random(uint8_t *buf, size_t len) {
    moonlightPlatformRandom(buf, len);
}

namespace {

constexpr const char *kConfigDir = "sdmc:/switch/moonlight-nx2";
constexpr const char *kConfigPath = "sdmc:/switch/moonlight-nx2/netbird.ini";
constexpr const char *kStatePath = "sdmc:/switch/moonlight-nx2/netbird.state";

class LibcBackend final : public tsnx::Backend {
public:
    tsnx::Result Socket(int d, int t, int p) override { return R(::socket(d, t, p)); }
    tsnx::Result Close(int fd) override { return R(::close(fd)); }
    tsnx::Result Connect(int fd, const sockaddr *a, socklen_t l) override { return R(::connect(fd, a, l)); }
    tsnx::Result Bind(int fd, const sockaddr *a, socklen_t l) override { return R(::bind(fd, a, l)); }
    tsnx::Result Listen(int fd, int b) override { return R(::listen(fd, b)); }
    tsnx::Result Accept(int fd, sockaddr *a, socklen_t *l) override { return R(::accept(fd, a, l)); }
    tsnx::Result Send(int fd, const void *b, size_t n, int f) override { return R(::send(fd, b, n, f)); }
    tsnx::Result SendTo(int fd, const void *b, size_t n, int f, const sockaddr *a, socklen_t l) override {
        return R(::sendto(fd, b, n, f, a, l));
    }
    tsnx::Result Recv(int fd, void *b, size_t n, int f) override { return R(::recv(fd, b, n, f)); }
    tsnx::Result RecvFrom(int fd, void *b, size_t n, int f, sockaddr *a, socklen_t *l) override {
        return R(::recvfrom(fd, b, n, f, a, l));
    }
    tsnx::Result Poll(pollfd *fds, nfds_t n, int t) override { return R(::poll(fds, n, t)); }
    tsnx::Result Shutdown(int fd, int h) override { return R(::shutdown(fd, h)); }
    tsnx::Result GetSockName(int fd, sockaddr *a, socklen_t *l) override { return R(::getsockname(fd, a, l)); }
    tsnx::Result GetPeerName(int fd, sockaddr *a, socklen_t *l) override { return R(::getpeername(fd, a, l)); }
    tsnx::Result GetSockOpt(int fd, int lv, int n, void *v, socklen_t *l) override {
        return R(::getsockopt(fd, lv, n, v, l));
    }
    tsnx::Result SetSockOpt(int fd, int lv, int n, const void *v, socklen_t l) override {
        return R(::setsockopt(fd, lv, n, v, l));
    }
    tsnx::Result Fcntl(int fd, int cmd, int arg) override { return R(::fcntl(fd, cmd, arg)); }
    int Errno(tsnx::Err e) override {
        switch (e) {
            case tsnx::Err::Again: return EAGAIN;
            case tsnx::Err::InProgress: return EINPROGRESS;
            case tsnx::Err::ConnRefused: return ECONNREFUSED;
            case tsnx::Err::ConnReset: return ECONNRESET;
            case tsnx::Err::NotConn: return ENOTCONN;
            case tsnx::Err::BadF: return EBADF;
            case tsnx::Err::Inval: return EINVAL;
            case tsnx::Err::AddrInUse: return EADDRINUSE;
            case tsnx::Err::IsConn: return EISCONN;
            case tsnx::Err::TimedOut: return ETIMEDOUT;
            case tsnx::Err::Pipe: return EPIPE;
            case tsnx::Err::AfNoSupport: return EAFNOSUPPORT;
            case tsnx::Err::NoBufs: return ENOBUFS;
        }
        return EINVAL;
    }
    int DontWaitFlag() override { return MSG_DONTWAIT; }
    int NonBlockFlag() override { return O_NONBLOCK; }

private:
    static tsnx::Result R(int64_t r) { return {r, r < 0 ? errno : 0}; }
};

struct NetbirdConfig {
    bool enabled = false;
    std::string management_url = "https://api.netbird.io";
    std::string setup_key;
    std::string jwt_token;
    std::string sso_url;
    std::string hostname = "switch2";
    std::string excluded_routes;
    std::string selected_routes = "*";  // "*" = all advertised subnet routes
    std::string exit_node;              // selected exit peer, empty = none
    bool accept_routes = true;
    bool accept_exit_node = false;
};

std::mutex g_mu;
std::mutex g_restart_mu;
NetbirdConfig g_cfg;
MoonlightNetbirdSnapshot g_snap{};
LibcBackend g_backend;
std::unique_ptr<tsnx::Runtime> g_runtime;
std::unique_ptr<tsnx::VSock> g_vsock;
std::string g_details_routes, g_details_exits, g_details_peers;
std::atomic<tsnx::VSock *> g_active_vsock{nullptr};
bool g_initialized = false;

void LogMsg(const char *fmt, ...) {
    char buf[256];
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(buf, sizeof(buf), fmt, ap);
    va_end(ap);
    if (n > 0) {
        size_t len = static_cast<size_t>(n) < sizeof(buf) ? static_cast<size_t>(n) : sizeof(buf) - 1;
        moonlightPlatformLog(reinterpret_cast<const uint8_t *>(buf), len);
    }
}

// Milestones of the settings/engine flow, written synchronously so the last
// line survives if the process dies right after (sdmc:/switch/moonlight-nx2/trace.log).
void Trace(const char *fmt, ...) {
    char buf[320];
    va_list ap;
    va_start(ap, fmt);
    int n = vsnprintf(buf, sizeof(buf) - 1, fmt, ap);
    va_end(ap);
    if (n <= 0) return;
    size_t len = static_cast<size_t>(n) < sizeof(buf) - 1 ? static_cast<size_t>(n) : sizeof(buf) - 2;
    buf[len++] = '\n';
    buf[len] = 0;
    FILE *f = fopen("sdmc:/switch/moonlight-nx2/trace.log", "a");
    if (!f) return;
    fwrite(buf, 1, len, f);
    fclose(f);
}

}  // namespace

extern "C" void moonlightNetbirdTrace(const char *msg) {
    Trace("%s", msg ? msg : "");
}

namespace {

void Trim(std::string &s) {
    while (!s.empty() && (s.back() == '\r' || s.back() == '\n' || s.back() == ' ' || s.back() == '\t')) s.pop_back();
    size_t i = 0;
    while (i < s.size() && (s[i] == ' ' || s[i] == '\t')) i++;
    if (i > 0) s.erase(0, i);
}

bool FileExists(const char *path) {
    struct stat st{};
    return stat(path, &st) == 0;
}

void LoadConfigLocked() {
    mkdir("sdmc:/switch", 0777);
    mkdir(kConfigDir, 0777);
    FILE *f = FileExists(kConfigPath) ? fopen(kConfigPath, "r") : nullptr;
    if (!f) return;
    auto parseLine = [](std::string s) {
        auto hash = s.find('#');
        if (hash != std::string::npos) s.erase(hash);
        Trim(s);
        auto eq = s.find('=');
        if (eq == std::string::npos) return;
        std::string k = s.substr(0, eq), v = s.substr(eq + 1);
        Trim(k);
        Trim(v);
        if (k == "enabled") g_cfg.enabled = (v == "1" || v == "true" || v == "yes" || v == "on");
        else if (k == "management_url" && !v.empty()) g_cfg.management_url = v;
        else if (k == "setup_key") g_cfg.setup_key = v;
        else if (k == "jwt_token") g_cfg.jwt_token = v;
        else if (k == "hostname" && !v.empty()) g_cfg.hostname = v;
        else if (k == "excluded_routes") g_cfg.excluded_routes = v;
        else if (k == "selected_routes" && !v.empty()) g_cfg.selected_routes = v;
        else if (k == "exit_node") g_cfg.exit_node = v;
        else if (k == "accept_routes") g_cfg.accept_routes = (v == "1" || v == "true" || v == "yes" || v == "on");
        else if (k == "accept_exit_node") g_cfg.accept_exit_node = (v == "1" || v == "true" || v == "yes" || v == "on");
    };
    // JWTs are several KB: read full lines, not a fixed 512-byte buffer.
    std::string line;
    char chunk[512];
    while (fgets(chunk, sizeof(chunk), f)) {
        line += chunk;
        if (line.back() != '\n' && strlen(chunk) == sizeof(chunk) - 1) continue;
        parseLine(line);
        line.clear();
    }
    if (!line.empty()) parseLine(line);
    fclose(f);
}

void SaveConfigLocked() {
    mkdir("sdmc:/switch", 0777);
    mkdir(kConfigDir, 0777);
    FILE *f = fopen(kConfigPath, "w");
    if (!f) return;
    fprintf(f, "enabled=%d\n", g_cfg.enabled ? 1 : 0);
    fprintf(f, "management_url=%s\n", g_cfg.management_url.c_str());
    fprintf(f, "setup_key=%s\n", g_cfg.setup_key.c_str());
    fprintf(f, "jwt_token=%s\n", g_cfg.jwt_token.c_str());
    fprintf(f, "hostname=%s\n", g_cfg.hostname.c_str());
    fprintf(f, "excluded_routes=%s\n", g_cfg.excluded_routes.c_str());
    fprintf(f, "selected_routes=%s\n", g_cfg.selected_routes.c_str());
    fprintf(f, "exit_node=%s\n", g_cfg.exit_node.c_str());
    fprintf(f, "accept_routes=%d\n", g_cfg.accept_routes ? 1 : 0);
    fprintf(f, "accept_exit_node=%d\n", g_cfg.accept_exit_node ? 1 : 0);
    fclose(f);
}

NetbirdConfig ConfigCopy() {
    std::lock_guard<std::mutex> lock(g_mu);
    return g_cfg;
}

void SyncSnapshotConfigLocked() {
    g_snap.enabled = g_cfg.enabled ? 1 : 0;
    g_snap.setup_key_set = g_cfg.setup_key.empty() ? 0 : 1;
    g_snap.jwt_token_set = g_cfg.jwt_token.empty() ? 0 : 1;
    snprintf(g_snap.sso_url, sizeof(g_snap.sso_url), "%s", g_cfg.sso_url.c_str());
    g_snap.accept_routes = g_cfg.accept_routes ? 1 : 0;
    g_snap.accept_exit_node = g_cfg.accept_exit_node ? 1 : 0;
    snprintf(g_snap.hostname, sizeof(g_snap.hostname), "%s", g_cfg.hostname.c_str());
    snprintf(g_snap.management_url, sizeof(g_snap.management_url), "%s", g_cfg.management_url.c_str());
    snprintf(g_snap.excluded_routes, sizeof(g_snap.excluded_routes), "%s", g_cfg.excluded_routes.c_str());
}

void ClearDetailsLocked() {
    g_details_routes.clear();
    g_details_exits.clear();
    g_details_peers.clear();
    g_snap.routes_info[0] = 0;
    g_snap.exits_info[0] = 0;
    g_snap.peers_info[0] = 0;
}

void StoreDetailsLocked(const char *text) {
    g_details_routes.clear();
    g_details_exits.clear();
    g_details_peers.clear();
    std::string s(text ? text : "");
    size_t pos = 0;
    while (pos < s.size()) {
        size_t nl = s.find('\n', pos);
        if (nl == std::string::npos) nl = s.size();
        std::string line = s.substr(pos, nl - pos);
        pos = nl + 1;
        if (line.size() < 3 || line[1] != '\t') continue;
        std::string body = line.substr(2) + "\n";
        if (line[0] == 'R') g_details_routes += body;
        else if (line[0] == 'X') g_details_exits += body;
        else if (line[0] == 'P') g_details_peers += body;
    }
    snprintf(g_snap.routes_info, sizeof(g_snap.routes_info), "%s", g_details_routes.c_str());
    snprintf(g_snap.exits_info, sizeof(g_snap.exits_info), "%s", g_details_exits.c_str());
    snprintf(g_snap.peers_info, sizeof(g_snap.peers_info), "%s", g_details_peers.c_str());
}

void RefreshSsoQrLocked() {
    g_snap.qr_size = 0;
    memset(g_snap.qr, 0, sizeof(g_snap.qr));
    if (g_cfg.sso_url.empty()) return;
    uint8_t temp[qrcodegen_BUFFER_LEN_FOR_VERSION(10)];
    uint8_t qr[qrcodegen_BUFFER_LEN_FOR_VERSION(10)];
    if (!qrcodegen_encodeText(g_cfg.sso_url.c_str(), temp, qr, qrcodegen_Ecc_MEDIUM,
                              qrcodegen_VERSION_MIN, 10, qrcodegen_Mask_AUTO, true))
        return;
    int n = qrcodegen_getSize(qr);
    if (n <= 0 || n > 61) return;
    for (int y = 0; y < n; y++)
        for (int x = 0; x < n; x++)
            g_snap.qr[y * n + x] = qrcodegen_getModule(qr, x, y) ? 1 : 0;
    g_snap.qr_size = static_cast<uint8_t>(n);
}

// Restart worker: same libnx-thread pattern as the engine and the keyboard.
// RestartRuntime() is called from the render thread (intents, prompt
// finishers); teardown/bring-up must not run there.
Thread g_restart_thread;
std::mutex g_restart_state_mu;
bool g_restart_thread_started = false;
bool g_restart_running = false;
bool g_restart_pending = false;
alignas(0x1000) static char g_restart_stack[0x40000];

void RestartOnce() {
        Trace("restart: begin");
        std::lock_guard<std::mutex> serial(g_restart_mu);

        std::unique_ptr<tsnx::Runtime> old_runtime;
        std::unique_ptr<tsnx::VSock> old_vsock;
        {
            std::lock_guard<std::mutex> lock(g_mu);
            g_active_vsock.store(nullptr, std::memory_order_release);
            old_vsock = std::move(g_vsock);
            old_runtime = std::move(g_runtime);
        }
        if (old_vsock) old_vsock->CloseAll();
        if (old_runtime) old_runtime->Stop();
        old_vsock.reset();
        old_runtime.reset();
        Trace("restart: old stopped");

        NetbirdConfig cfg = ConfigCopy();
        {
            std::lock_guard<std::mutex> lock(g_mu);
            g_snap.state = ML_NB_STATE_OFF;
            g_snap.self_ip[0] = 0;
            g_snap.peer_count = 0;
            g_snap.last_error[0] = 0;
            ClearDetailsLocked();
            SyncSnapshotConfigLocked();
            if (!cfg.enabled) { Trace("restart: disabled"); return; }
            // Empty credentials are valid: the engine starts the SSO device flow,
            // which produces the LoginUrl event with the QR code.
            g_snap.state = ML_NB_STATE_STARTING;
        }

        tsnx::RuntimeConfig rc;
        rc.management_url = cfg.management_url;
        rc.setup_key = cfg.setup_key;
        rc.jwt_token = cfg.jwt_token;
        rc.hostname = cfg.hostname;
        rc.state_path = kStatePath;
        rc.accept_routes = cfg.accept_routes;
        rc.accept_exit_node = cfg.accept_exit_node;
        rc.excluded_routes = cfg.excluded_routes;
        rc.selected_routes = cfg.selected_routes;
        rc.exit_node = cfg.exit_node;
        rc.on_event = [](const TsnxEvent &ev) {
        if (ev.kind != TSNX_EVENT_DETAILS && ev.kind != TSNX_EVENT_PEERS)
            Trace("ev kind=%u value=%lld text=%.100s", static_cast<unsigned>(ev.kind),
                  static_cast<long long>(ev.value), ev.text ? ev.text : "");
        std::lock_guard<std::mutex> lock(g_mu);
        switch (ev.kind) {
            case TSNX_EVENT_ADDRESSES:
                if (ev.text && ev.text[0]) {
                    snprintf(g_snap.self_ip, sizeof(g_snap.self_ip), "%s", ev.text);
                    char *sp = strchr(g_snap.self_ip, ' ');
                    if (sp) *sp = 0;
                    g_snap.state = ML_NB_STATE_CONNECTED;
                }
                break;
            case TSNX_EVENT_LOGIN_URL:
                if (ev.text && ev.text[0]) {
                    snprintf(g_snap.sso_url, sizeof(g_snap.sso_url), "%s", ev.text);
                    g_cfg.sso_url = ev.text;
                    RefreshSsoQrLocked();
                    g_snap.last_error[0] = 0;
                }
                break;
            case TSNX_EVENT_JWT:
                if (ev.text && ev.text[0]) {
                    g_cfg.jwt_token = ev.text;
                    g_cfg.sso_url.clear();
                    g_snap.sso_url[0] = 0;
                    g_snap.qr_size = 0;
                    g_snap.jwt_token_set = 1;
                    g_snap.setup_key_set = 0;
                    SaveConfigLocked();
                    LogMsg("netbird: SSO login stored");
                }
                break;
            case TSNX_EVENT_AUTHORIZED:
                if (g_snap.state == ML_NB_STATE_STARTING) g_snap.state = ML_NB_STATE_CONNECTED;
                break;
            case TSNX_EVENT_PEERS:
                g_snap.peer_count = ev.value;
                break;
            case TSNX_EVENT_ERROR:
                if (ev.text && ev.text[0]) {
                    if (strncmp(ev.text, "netbird SSO", 11) == 0) {
                        g_cfg.sso_url.clear();
                        g_snap.sso_url[0] = 0;
                        g_snap.qr_size = 0;
                    }
                    snprintf(g_snap.last_error, sizeof(g_snap.last_error), "%s", ev.text);
                    if (g_snap.state == ML_NB_STATE_STARTING) g_snap.state = ML_NB_STATE_ERROR;
                    LogMsg("netbird: %s", ev.text);
                }
                break;
            case TSNX_EVENT_DETAILS:
                StoreDetailsLocked(ev.text);
                break;
            case TSNX_EVENT_CONTROL:
                if (!ev.value && g_snap.state == ML_NB_STATE_CONNECTED) g_snap.state = ML_NB_STATE_STARTING;
                break;
            default: break;
        }
        };
        std::string err;
        Trace("restart: calling Start url=%s", cfg.management_url.c_str());
        auto *runtime = tsnx::Runtime::Start(rc, &err).release();
        if (!runtime) {
        std::lock_guard<std::mutex> lock(g_mu);
        g_snap.state = ML_NB_STATE_ERROR;
        snprintf(g_snap.last_error, sizeof(g_snap.last_error), "%s", err.c_str());
        LogMsg("netbird: start failed: %s", err.c_str());
        Trace("restart: Start failed: %s", err.c_str());
        return;
        }
        Trace("restart: Start ok, building VSock");
        auto runtime_ptr = std::unique_ptr<tsnx::Runtime>(runtime);
        auto vsock = std::unique_ptr<tsnx::VSock>(new tsnx::VSock(g_backend, *runtime_ptr));
        std::lock_guard<std::mutex> lock(g_mu);
        g_runtime = std::move(runtime_ptr);
        g_vsock = std::move(vsock);
        g_active_vsock.store(g_vsock.get(), std::memory_order_release);
        LogMsg("netbird: engine started (%s)", cfg.management_url.c_str());
        Trace("restart: engine up");
}

void RestartWorker(void *) {
    for (;;) {
        RestartOnce();
        bool again;
        {
            std::lock_guard<std::mutex> lock(g_restart_state_mu);
            again = g_restart_pending;
            g_restart_pending = false;
            if (!again) g_restart_running = false;
        }
        if (!again) return;
    }
}

void JoinRestartWorker() {
    {
        std::lock_guard<std::mutex> lock(g_restart_state_mu);
        g_restart_pending = false;
    }
    if (!g_restart_thread_started) return;
    threadWaitForExit(&g_restart_thread);
    threadClose(&g_restart_thread);
    g_restart_thread_started = false;
    {
        std::lock_guard<std::mutex> lock(g_restart_state_mu);
        g_restart_running = false;
        g_restart_pending = false;
    }
}

void RestartRuntime() {
    Trace("restart: requested");
    bool start;
    {
        std::lock_guard<std::mutex> lock(g_restart_state_mu);
        g_restart_pending = true;
        start = !g_restart_running;
        if (start) g_restart_running = true;
    }
    if (!start) return;  // the worker loops and picks the pending request up
    // Reuse of a libnx Thread requires closing the finished one first.
    if (g_restart_thread_started) {
        threadWaitForExit(&g_restart_thread);
        threadClose(&g_restart_thread);
        g_restart_thread_started = false;
    }
    if (R_FAILED(threadCreate(&g_restart_thread, RestartWorker, nullptr, g_restart_stack,
                              sizeof(g_restart_stack), 0x2C, -2))) {
        std::lock_guard<std::mutex> lock(g_restart_state_mu);
        g_restart_running = false;
        g_restart_pending = false;
        Trace("restart: threadCreate failed");
        return;
    }
    if (R_FAILED(threadStart(&g_restart_thread))) {
        threadClose(&g_restart_thread);
        std::lock_guard<std::mutex> lock(g_restart_state_mu);
        g_restart_running = false;
        g_restart_pending = false;
        Trace("restart: threadStart failed");
        return;
    }
    g_restart_thread_started = true;
}

// Leaving the app: stop synchronously so no worker is still touching the C++
// state when exit() runs the static destructors.
void StopRuntimeForExit() {
    {
        std::lock_guard<std::mutex> lock(g_mu);
        g_cfg.enabled = false;  // in memory only; the saved config stays on
    }
    JoinRestartWorker();
    RestartOnce();
}

// swkbdShow blocks until the applet closes, so all swkbd applet calls run on
// one dedicated thread (same pattern as software_keyboard.c); the render
// thread only asks for a prompt and polls the result.
namespace {
Thread g_kbd_thread;
bool g_kbd_open = false;
bool g_kbd_done = false;
bool g_kbd_ok = false;
char g_kbd_buf[256];
char g_kbd_header[96];
char g_kbd_guide[192];
char g_kbd_initial[192];
char g_kbd_stack[0x40000] __attribute__((aligned(0x1000)));

void KbdRun(void *) {
    SwkbdConfig cfg;
    Result rc = swkbdCreate(&cfg, 0);
    if (R_SUCCEEDED(rc)) {
        swkbdConfigMakePresetDefault(&cfg);
        swkbdConfigSetHeaderText(&cfg, g_kbd_header);
        if (g_kbd_guide[0]) swkbdConfigSetGuideText(&cfg, g_kbd_guide);
        if (g_kbd_initial[0]) swkbdConfigSetInitialText(&cfg, g_kbd_initial);
        swkbdConfigSetStringLenMax(&cfg, sizeof g_kbd_buf - 1);
        Trace("kbd: show");
        rc = swkbdShow(&cfg, g_kbd_buf, sizeof g_kbd_buf);
        swkbdClose(&cfg);
        Trace("kbd: returned rc=%d", rc);
    } else {
        Trace("kbd: create failed rc=%d", rc);
    }
    g_kbd_ok = R_SUCCEEDED(rc) && g_kbd_buf[0];
    __atomic_store_n(&g_kbd_done, true, __ATOMIC_RELEASE);
}

bool SwkbdPrompt(const char *header, const char *guide, const char *initial) {
    // A previous keyboard still closing: caller polls until it can retry.
    if (__atomic_load_n(&g_kbd_open, __ATOMIC_ACQUIRE)) return false;
    snprintf(g_kbd_header, sizeof g_kbd_header, "%s", header ? header : "");
    snprintf(g_kbd_guide, sizeof g_kbd_guide, "%s", guide ? guide : "");
    snprintf(g_kbd_initial, sizeof g_kbd_initial, "%s", initial ? initial : "");
    g_kbd_buf[0] = 0;
    g_kbd_done = false;
    g_kbd_ok = false;
    __atomic_store_n(&g_kbd_open, true, __ATOMIC_RELEASE);
    if (R_FAILED(threadCreate(&g_kbd_thread, KbdRun, nullptr, g_kbd_stack, sizeof g_kbd_stack, 0x2C, -2)) ||
        R_FAILED(threadStart(&g_kbd_thread))) {
        __atomic_store_n(&g_kbd_open, false, __ATOMIC_RELEASE);
        Trace("kbd: threadCreate failed");
        return false;
    }
    return true;  // pending: the caller polls with SwkbdPoll()
}

// 0 none, 1 still open, 2 text ready (in out), 3 closed without text.
int SwkbdPoll(std::string *out_text) {
    if (!__atomic_load_n(&g_kbd_open, __ATOMIC_ACQUIRE)) return 0;
    if (!__atomic_load_n(&g_kbd_done, __ATOMIC_ACQUIRE)) return 1;
    threadWaitForExit(&g_kbd_thread);
    threadClose(&g_kbd_thread);
    __atomic_store_n(&g_kbd_open, false, __ATOMIC_RELEASE);
    if (!g_kbd_ok) return 3;
    std::string s(g_kbd_buf);
    Trim(s);
    *out_text = std::move(s);
    return 2;
}
}  // namespace

template <class T>
T ToRet(const tsnx::Result &r) {
    if (r.ret < 0) errno = r.err;
    return static_cast<T>(r.ret);
}

tsnx::VSock *ActiveLayer() {
    tsnx::VSock *v = g_active_vsock.load(std::memory_order_acquire);
    if (!v || tsnx::Runtime::InInternal()) return nullptr;
    return v;
}

} // namespace

namespace {

// Which prompt the keyboard is serving. The poll below finishes the flow on
// the render thread once the user closes the keyboard applet.
enum PendingPrompt { PROMPT_NONE = 0, PROMPT_URL, PROMPT_KEY, PROMPT_HOST, PROMPT_EXCLUDED };
PendingPrompt g_pending = PROMPT_NONE;

// NetBird setup keys look like "sk-<word>[.<word>...]" (IDs are 13+ chars);
// reject obvious garbage before it ever reaches the engine.
bool SetupKeyLooksValid(const std::string &key) {
    if (key.empty()) return false;
    bool ok = key.rfind("sk-", 0) == 0 && key.size() >= 16;
    // Self-hosted instances issue plain long keys too; accept those.
    if (!ok) ok = key.find('-') != std::string::npos && key.size() >= 20;
    return ok;
}

void FinishPromptUrl(const std::string &entered) {
    Trace("finish: url");
    bool enabled;
    {
        std::lock_guard<std::mutex> lock(g_mu);
        if (g_cfg.management_url != entered) remove(kStatePath);
        g_cfg.management_url = entered;
        enabled = g_cfg.enabled;
        SaveConfigLocked();
    }
    if (enabled) RestartRuntime();
}

void FinishPromptKey(const std::string &entered) {
    bool enabled;
    {
        std::lock_guard<std::mutex> lock(g_mu);
        if (!entered.empty() && entered != g_cfg.setup_key) remove(kStatePath);
        g_cfg.setup_key = entered;
        if (!entered.empty()) {
            g_cfg.jwt_token.clear();
            g_cfg.sso_url.clear();
            g_snap.jwt_token_set = 0;
            g_snap.sso_url[0] = 0;
            g_snap.qr_size = 0;
        }
        enabled = g_cfg.enabled;
        SaveConfigLocked();
    }
    // Entering a key is itself the credential choice: start the engine.
    if (!entered.empty()) {
        std::lock_guard<std::mutex> lock(g_mu);
        g_cfg.enabled = true;
        SaveConfigLocked();
    }
    if (!entered.empty() || enabled) RestartRuntime();
}

void FinishPromptHost(const std::string &entered) {
    bool enabled;
    {
        std::lock_guard<std::mutex> lock(g_mu);
        g_cfg.hostname = entered.empty() ? g_cfg.hostname : entered;
        enabled = g_cfg.enabled;
        SaveConfigLocked();
    }
    if (enabled) RestartRuntime();
}

void FinishPromptExcluded(const std::string &entered) {
    bool enabled;
    {
        std::lock_guard<std::mutex> lock(g_mu);
        g_cfg.excluded_routes = entered;
        enabled = g_cfg.enabled;
        SaveConfigLocked();
    }
    if (enabled) RestartRuntime();
}

// Called from GetSnapshot each frame: finishes the prompt the user closed.
void PollPendingPrompt() {
    if (g_pending == PROMPT_NONE) return;
    std::string entered;
    int state = SwkbdPoll(&entered);
    if (state == 1) return;  // keyboard still up
    PendingPrompt done = g_pending;
    g_pending = PROMPT_NONE;
    Trace("prompt: poll done=%d state=%d", static_cast<int>(done), state);
    if (state != 2) return;  // closed without text: keep the old value
    switch (done) {
        case PROMPT_URL: {
            if (entered.find("://") == std::string::npos) entered = "https://" + entered;
            while (!entered.empty() && entered.back() == '/') entered.pop_back();
            FinishPromptUrl(entered);
            break;
        }
        case PROMPT_KEY: {
            if (entered.empty()) return;
            if (!SetupKeyLooksValid(entered)) {
                std::lock_guard<std::mutex> lock(g_mu);
                snprintf(g_snap.last_error, sizeof(g_snap.last_error),
                         "invalid setup key format (expected sk-... or a long key)");
                g_snap.state = ML_NB_STATE_ERROR;
                return;
            }
            FinishPromptKey(entered);
            break;
        }
        case PROMPT_HOST: FinishPromptHost(entered); break;
        case PROMPT_EXCLUDED: FinishPromptExcluded(entered); break;
        default: break;
    }
}

}  // namespace

extern "C" void moonlightNetbirdInit(void) {
    {
        std::lock_guard<std::mutex> lock(g_mu);
        if (g_initialized) return;
        g_initialized = true;
        LoadConfigLocked();
        SyncSnapshotConfigLocked();
    }
    // Do not auto-start on first run: the setup guide asks the user to pick
    // SSO or a setup key first. Restarting later drives the engine.
    if (!g_cfg.setup_key.empty() || !g_cfg.jwt_token.empty()) RestartRuntime();
}

extern "C" void moonlightNetbirdStop(void) {
    StopRuntimeForExit();
}

extern "C" void moonlightNetbirdGetSnapshot(MoonlightNetbirdSnapshot *out) {
    if (!out) return;
    PollPendingPrompt();
    std::lock_guard<std::mutex> lock(g_mu);
    if (!g_initialized) {
        g_initialized = true;
        LoadConfigLocked();
        SyncSnapshotConfigLocked();
    }
    *out = g_snap;
}

extern "C" void moonlightNetbirdToggle(void) {
    {
        std::lock_guard<std::mutex> lock(g_mu);
        g_cfg.enabled = !g_cfg.enabled;
        SaveConfigLocked();
    }
    RestartRuntime();
}

extern "C" bool moonlightNetbirdPromptManagementUrl(void) {
    NetbirdConfig c = ConfigCopy();
    if (g_pending != PROMPT_NONE) return false;
    Trace("prompt: url");
    if (!SwkbdPrompt("NetBird Management URL", "https://api.netbird.io or your self-hosted server",
                     c.management_url.c_str()))
        return false;
    g_pending = PROMPT_URL;
    return true;
}

extern "C" bool moonlightNetbirdPromptSetupKey(void) {
    NetbirdConfig c = ConfigCopy();
    if (g_pending != PROMPT_NONE) return false;
    Trace("prompt: key");
    if (!SwkbdPrompt("NetBird Setup Key", "Setup key from the NetBird dashboard",
                     c.setup_key.c_str()))
        return false;
    g_pending = PROMPT_KEY;
    return true;
}

extern "C" bool moonlightNetbirdPromptHostname(void) {
    NetbirdConfig c = ConfigCopy();
    if (g_pending != PROMPT_NONE) return false;
    Trace("prompt: host");
    if (!SwkbdPrompt("NetBird Hostname", "Name shown for this console in your NetBird network",
                     c.hostname.c_str()))
        return false;
    g_pending = PROMPT_HOST;
    return true;
}

extern "C" bool moonlightNetbirdPromptExcludedRoutes(void) {
    NetbirdConfig c = ConfigCopy();
    if (g_pending != PROMPT_NONE) return false;
    Trace("prompt: excluded");
    if (!SwkbdPrompt("Excluded routes", "CIDRs to keep outside the VPN, comma separated (blank = none)",
                     c.excluded_routes.c_str()))
        return false;
    g_pending = PROMPT_EXCLUDED;
    return true;
}

extern "C" bool moonlightNetbirdToggleRoutes(void) {
    NetbirdConfig c = ConfigCopy();
    {
        std::lock_guard<std::mutex> lock(g_mu);
        g_cfg.accept_routes = !c.accept_routes;
        if (g_cfg.accept_routes && g_cfg.selected_routes == "-") g_cfg.selected_routes = "*";
        SaveConfigLocked();
    }
    if (c.enabled) RestartRuntime();
    return true;
}

extern "C" bool moonlightNetbirdToggleExitNode(void) {
    NetbirdConfig c = ConfigCopy();
    {
        std::lock_guard<std::mutex> lock(g_mu);
        g_cfg.accept_exit_node = !c.accept_exit_node;
        if (!g_cfg.accept_exit_node) g_cfg.exit_node.clear();
        SaveConfigLocked();
    }
    if (c.enabled) RestartRuntime();
    return true;
}

extern "C" bool moonlightNetbirdToggleRoute(int index) {
    if (index < 0) return false;
    std::string networks[64];
    size_t count = 0;
    {
        std::lock_guard<std::mutex> lock(g_mu);
        size_t pos = 0;
        while (pos < g_details_routes.size() && count < 64) {
            size_t nl = g_details_routes.find('\n', pos);
            if (nl == std::string::npos) nl = g_details_routes.size();
            std::string line = g_details_routes.substr(pos, nl - pos);
            pos = nl + 1;
            auto tab = line.find('\t');
            if (tab != std::string::npos && tab > 0) networks[count++] = line.substr(0, tab);
        }
        if (static_cast<size_t>(index) >= count) return false;
        if (g_cfg.selected_routes.empty() || g_cfg.selected_routes == "*") {
            std::string all;
            for (size_t i = 0; i < count; i++) {
                if (i) all += ",";
                all += networks[i];
            }
            g_cfg.selected_routes = std::move(all);
        }
        std::string sel = g_cfg.selected_routes == "-" ? "" : g_cfg.selected_routes;
        std::string target = networks[index];
        std::string out, item;
        bool found = false, first = true;
        size_t p = 0;
        while (p <= sel.size()) {
            size_t c = sel.find(',', p);
            if (c == std::string::npos) c = sel.size();
            item = sel.substr(p, c - p);
            if (!item.empty()) {
                if (item == target) {
                    found = true;
                } else {
                    if (!first) out += ",";
                    out += item;
                    first = false;
                }
            }
            p = c + 1;
        }
        if (!found) {
            if (!out.empty()) out += ",";
            out += target;
        }
        sel = out;
        if (sel.empty()) sel = "-";
        else if (count > 0) {
            bool all = true;
            for (size_t i = 0; i < count; i++) {
                if (("," + sel + ",").find("," + networks[i] + ",") == std::string::npos) {
                    all = false;
                    break;
                }
            }
            if (all) sel = "*";
        }
        g_cfg.selected_routes = sel;
        SaveConfigLocked();
    }
    RestartRuntime();
    return true;
}

extern "C" bool moonlightNetbirdSelectExit(int index) {
    {
        std::lock_guard<std::mutex> lock(g_mu);
        if (index < 0) {
            g_cfg.accept_exit_node = false;
            g_cfg.exit_node.clear();
        } else {
            size_t pos = 0;
            int cur = 0;
            std::string chosen;
            while (pos < g_details_exits.size()) {
                size_t nl = g_details_exits.find('\n', pos);
                if (nl == std::string::npos) nl = g_details_exits.size();
                std::string line = g_details_exits.substr(pos, nl - pos);
                pos = nl + 1;
                auto tab = line.find('\t');
                if (tab == std::string::npos) continue;
                if (cur == index) {
                    chosen = line.substr(0, tab);
                    break;
                }
                cur++;
            }
            if (chosen.empty()) return false;
            g_cfg.accept_exit_node = true;
            g_cfg.exit_node = chosen;
        }
        SaveConfigLocked();
    }
    RestartRuntime();
    return true;
}

// Forget the saved credentials and stop the tunnel; the setup guide returns.
extern "C" void moonlightNetbirdLogout(void) {
    {
        std::lock_guard<std::mutex> lock(g_mu);
        remove(kStatePath);
        g_cfg.setup_key.clear();
        g_cfg.jwt_token.clear();
        g_cfg.sso_url.clear();
        g_cfg.enabled = false;
        g_snap.setup_key_set = 0;
        g_snap.jwt_token_set = 0;
        g_snap.sso_url[0] = 0;
        g_snap.qr_size = 0;
        g_snap.state = ML_NB_STATE_OFF;
        g_snap.self_ip[0] = 0;
        g_snap.peer_count = 0;
        g_snap.last_error[0] = 0;
        SaveConfigLocked();
    }
    RestartRuntime();
}

extern "C" void moonlightNetbirdStartSso(void) {
    Trace("entry: StartSso");
    {
        std::lock_guard<std::mutex> lock(g_mu);
        remove(kStatePath);
        g_cfg.enabled = true;
        g_cfg.setup_key.clear();
        g_cfg.jwt_token.clear();
        g_cfg.sso_url.clear();
        g_snap.setup_key_set = 0;
        g_snap.jwt_token_set = 0;
        g_snap.sso_url[0] = 0;
        g_snap.qr_size = 0;
        g_snap.last_error[0] = 0;
        SyncSnapshotConfigLocked();
        SaveConfigLocked();
    }
    RestartRuntime();
}

extern "C" int tsnx_ml_socket(int domain, int type, int protocol) {
    if (tsnx::VSock *v = ActiveLayer()) return ToRet<int>(v->Socket(domain, type, protocol));
    return ::socket(domain, type, protocol);
}

extern "C" int tsnx_ml_close(int fd) {
    if (tsnx::VSock *v = ActiveLayer()) return ToRet<int>(v->Close(fd));
    return ::close(fd);
}

extern "C" int tsnx_ml_connect(int fd, const struct sockaddr *addr, socklen_t len) {
    if (tsnx::VSock *v = ActiveLayer()) return ToRet<int>(v->Connect(fd, addr, len));
    return ::connect(fd, addr, len);
}

extern "C" ssize_t tsnx_ml_send(int fd, const void *buf, size_t len, int flags) {
    if (tsnx::VSock *v = ActiveLayer()) return ToRet<ssize_t>(v->Send(fd, buf, len, flags));
    return ::send(fd, buf, len, flags);
}

extern "C" ssize_t tsnx_ml_sendto(int fd, const void *buf, size_t len, int flags, const struct sockaddr *to,
                                  socklen_t tolen) {
    if (tsnx::VSock *v = ActiveLayer()) return ToRet<ssize_t>(v->SendTo(fd, buf, len, flags, to, tolen));
    return ::sendto(fd, buf, len, flags, to, tolen);
}

extern "C" ssize_t tsnx_ml_recv(int fd, void *buf, size_t len, int flags) {
    if (tsnx::VSock *v = ActiveLayer()) return ToRet<ssize_t>(v->Recv(fd, buf, len, flags));
    return ::recv(fd, buf, len, flags);
}

extern "C" int tsnx_ml_poll(struct pollfd *fds, nfds_t n, int timeout_ms) {
    if (tsnx::VSock *v = ActiveLayer()) return ToRet<int>(v->Poll(fds, n, timeout_ms));
    return ::poll(fds, n, timeout_ms);
}

extern "C" int tsnx_ml_getsockopt(int fd, int level, int name, void *val, socklen_t *len) {
    if (tsnx::VSock *v = ActiveLayer()) return ToRet<int>(v->GetSockOpt(fd, level, name, val, len));
    return ::getsockopt(fd, level, name, val, len);
}

extern "C" int tsnx_ml_setsockopt(int fd, int level, int name, const void *val, socklen_t len) {
    if (tsnx::VSock *v = ActiveLayer()) return ToRet<int>(v->SetSockOpt(fd, level, name, val, len));
    return ::setsockopt(fd, level, name, val, len);
}

extern "C" int tsnx_ml_fcntl(int fd, int cmd, int arg) {
    if (tsnx::VSock *v = ActiveLayer()) return ToRet<int>(v->Fcntl(fd, cmd, arg));
    return ::fcntl(fd, cmd, arg);
}
