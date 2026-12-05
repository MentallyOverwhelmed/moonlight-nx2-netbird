/*
 * Wi-Fi power save, off while the app is in front and on again when it leaves or exits. A
 * worker thread owns the `wlan` session and applies each requested mode, so no radio call
 * runs on the frame loop. An SDK wrapper can replace the raw dispatch once it is upstream. SetPowerSaveMode
 * (IWirelessCommunicationService 108) takes a u8 of 0 or 1 on [15.0.0+]; there is no getter,
 * so on restores the system default. A refused service or a failed set ends the worker, and
 * the radio is left alone from then on.
 */
#include <stdbool.h>
#include <stdint.h>

#include <switch.h>

#define STACK_BYTES 0x4000
#define PRIORITY 0x2C
#define CMD_CREATE 0
#define CMD_SET_POWER_SAVE_MODE 108
#define REPORTS 8

typedef struct {
    uint32_t reason;
    bool enable;
    uint32_t result;
    uint64_t ns;
} Report;

static Thread worker;
static bool started, joined;
static Mutex lock;
static CondVar changed;
static bool pending, wanted = true, quitting, ended;
static uint32_t wanted_reason;
static Report reports[REPORTS];
static uint32_t written, taken;
static Result opened, created;
static char stack[STACK_BYTES] __attribute__((aligned(0x1000)));

static uint64_t now_ns(void) { return armTicksToNs(armGetSystemTick()); }

static void report(uint32_t reason, bool enable, Result result, uint64_t ns)
{
    if (written - taken < REPORTS)
        reports[written++ % REPORTS] = (Report){reason, enable, result, ns};
}

/* Applies each requested mode until stop or a failed set; called and returns with `lock` held. */
static void apply(Service *communication)
{
    for (;;) {
        while (!pending && !quitting)
            condvarWait(&changed, &lock);
        if (!pending)
            return;
        pending = false;
        const bool enable = wanted;
        const uint32_t reason = wanted_reason;
        mutexUnlock(&lock);
        const uint8_t mode = enable;
        const uint64_t start = now_ns();
        const Result result = serviceDispatchIn(communication, CMD_SET_POWER_SAVE_MODE, mode);
        const uint64_t took = now_ns() - start;
        mutexLock(&lock);
        report(reason, enable, result, took);
        if (R_FAILED(result))
            return;
    }
}

static void run(void *argument)
{
    (void)argument;
    Service creator = {0};
    Service communication = {0};
    const Result open_result = smGetService(&creator, "wlan");
    Result create_result = MAKERESULT(Module_Libnx, LibnxError_NotInitialized);
    if (R_SUCCEEDED(open_result))
        create_result = serviceDispatch(&creator, CMD_CREATE, .out_num_objects = 1,
                                        .out_objects = &communication);
    mutexLock(&lock);
    opened = open_result;
    created = create_result;
    if (R_SUCCEEDED(create_result))
        apply(&communication);
    ended = true;
    mutexUnlock(&lock);
    if (R_SUCCEEDED(create_result))
        serviceClose(&communication);
    if (R_SUCCEEDED(open_result))
        serviceClose(&creator);
}

/* Starts the worker; false when it did not start. */
bool moonlightWlanPowerSaveStart(void)
{
    if (started)
        return true;
    mutexInit(&lock);
    condvarInit(&changed);
    if (R_FAILED(threadCreate(&worker, run, NULL, stack, STACK_BYTES, PRIORITY, -2)))
        return false;
    if (R_FAILED(threadStart(&worker))) {
        threadClose(&worker);
        return false;
    }
    started = true;
    return true;
}

/* Asks the worker to set power save on or off; ignored once it has ended. */
void moonlightWlanPowerSave(bool enable, uint32_t reason)
{
    if (!started)
        return;
    mutexLock(&lock);
    if (!ended && !quitting) {
        pending = true;
        wanted = enable;
        wanted_reason = reason;
        condvarWakeOne(&changed);
    }
    mutexUnlock(&lock);
}

/*
 * The next finished set, oldest first. Once the worker ended without a set, the open and
 * create results come back once with `failed`.
 */
bool moonlightWlanPowerSaveReport(uint32_t *reason, bool *enable, uint32_t *result,
                                  uint64_t *ns, bool *failed, uint32_t refused[2])
{
    static bool refusal_told;
    if (!started)
        return false;
    mutexLock(&lock);
    bool found = taken != written;
    *failed = false;
    if (found) {
        const Report *next = &reports[taken++ % REPORTS];
        *reason = next->reason;
        *enable = next->enable;
        *result = next->result;
        *ns = next->ns;
    } else if (ended && R_FAILED(created) && !refusal_told) {
        refusal_told = true;
        found = *failed = true;
        refused[0] = opened;
        refused[1] = created;
    }
    mutexUnlock(&lock);
    return found;
}

/* Sets power save back on if it was last asked off, then ends the worker and closes `wlan`. */
void moonlightWlanPowerSaveStop(uint32_t reason)
{
    if (!started || joined)
        return;
    mutexLock(&lock);
    if (!wanted && !ended) {
        pending = true;
        wanted = true;
        wanted_reason = reason;
    }
    quitting = true;
    condvarWakeOne(&changed);
    mutexUnlock(&lock);
    threadWaitForExit(&worker);
    threadClose(&worker);
    joined = true;
}
