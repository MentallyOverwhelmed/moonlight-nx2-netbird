#pragma once

#include <stdbool.h>
#include <stddef.h>
#include <stdint.h>
#include <poll.h>
#include <sys/socket.h>

#ifdef __cplusplus
extern "C" {
#endif

enum {
    ML_NB_STATE_OFF = 0,
    ML_NB_STATE_STARTING = 1,
    ML_NB_STATE_CONNECTED = 2,
    ML_NB_STATE_ERROR = 3,
};

typedef struct {
    uint8_t enabled;
    uint8_t state;
    uint8_t setup_key_set;
    uint8_t jwt_token_set;
    uint8_t accept_routes;
    uint8_t accept_exit_node;
    uint32_t peer_count;
    char self_ip[48];
    char hostname[64];
    char management_url[160];
    char excluded_routes[192];
    char sso_url[256];
    char last_error[128];
    uint8_t qr_size;
    uint8_t qr[3721];
    char routes_info[2048];
    char exits_info[512];
    char peers_info[2048];
} MoonlightNetbirdSnapshot;

void moonlightNetbirdInit(void);
void moonlightNetbirdStop(void);
void moonlightNetbirdGetSnapshot(MoonlightNetbirdSnapshot *out);
void moonlightNetbirdToggle(void);
bool moonlightNetbirdPromptManagementUrl(void);
bool moonlightNetbirdPromptSetupKey(void);
bool moonlightNetbirdPromptHostname(void);
bool moonlightNetbirdPromptExcludedRoutes(void);
bool moonlightNetbirdToggleRoutes(void);
bool moonlightNetbirdToggleExitNode(void);
bool moonlightNetbirdToggleRoute(int index);
bool moonlightNetbirdSelectExit(int index);
void moonlightNetbirdStartSso(void);

int tsnx_ml_socket(int domain, int type, int protocol);
int tsnx_ml_close(int fd);
int tsnx_ml_connect(int fd, const struct sockaddr *addr, socklen_t len);
ssize_t tsnx_ml_send(int fd, const void *buf, size_t len, int flags);
ssize_t tsnx_ml_sendto(int fd, const void *buf, size_t len, int flags, const struct sockaddr *to, socklen_t tolen);
ssize_t tsnx_ml_recv(int fd, void *buf, size_t len, int flags);
int tsnx_ml_poll(struct pollfd *fds, nfds_t n, int timeout_ms);
int tsnx_ml_getsockopt(int fd, int level, int name, void *val, socklen_t *len);
int tsnx_ml_setsockopt(int fd, int level, int name, const void *val, socklen_t len);
int tsnx_ml_fcntl(int fd, int cmd, int arg);

#ifdef __cplusplus
}
#endif
