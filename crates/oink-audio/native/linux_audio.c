#define _POSIX_C_SOURCE 200809L

#include <errno.h>
#include <math.h>
#include <pipewire/extensions/metadata.h>
#include <pipewire/impl-module.h>
#include <pipewire/node.h>
#include <pipewire/pipewire.h>
#include <pthread.h>
#include <spa/param/audio/format-utils.h>
#include <spa/param/props.h>
#include <spa/pod/builder.h>
#include <spa/pod/iter.h>
#include <spa/pod/parser.h>
#include <spa/utils/json.h>
#include <stdarg.h>
#include <stdatomic.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>
#include <time.h>

#define OINK_MAX_SINKS 128
#define OINK_MAX_SOURCES 128
#define OINK_MAX_LINKS 512
#define OINK_MAX_CHANNELS 32
#define OINK_DEFAULT_RATE 48000u
#define OINK_DEFAULT_CHANNELS 2u
#define OINK_NS_PER_SEC 1000000000ULL
#define OINK_MIC_FEED_NAME "oink.microphone.feed"
#define OINK_MIC_INPUT_NAME "oink.microphone.input"

static void write_error(char *buf, size_t cap, const char *fmt, ...) {
    if (!buf || cap == 0) {
        return;
    }
    va_list args;
    va_start(args, fmt);
    vsnprintf(buf, cap, fmt, args);
    va_end(args);
    buf[cap - 1] = '\0';
}

static pthread_once_t pw_init_once = PTHREAD_ONCE_INIT;
static void ensure_pw_init(void) {
    pw_init(NULL, NULL);
}

static void init_pipewire(void) {
    pthread_once(&pw_init_once, ensure_pw_init);
}

static uint64_t timespec_diff_ns(uint64_t now_ns, int64_t ref_ns) {
    if (ref_ns < 0 || now_ns <= (uint64_t)ref_ns) {
        return 0;
    }
    return now_ns - (uint64_t)ref_ns;
}

static void add_ms_to_realtime_timespec(struct timespec *ts, long ms) {
    clock_gettime(CLOCK_REALTIME, ts);
    ts->tv_sec += ms / 1000;
    ts->tv_nsec += (ms % 1000) * 1000000L;
    if (ts->tv_nsec >= 1000000000L) {
        ts->tv_sec += 1;
        ts->tv_nsec -= 1000000000L;
    }
}

/* ============================================================================
 * Shared Registry Watcher + Endpoint Controls (Devices, Default, Mute/Volume)
 * ============================================================================ */

typedef struct OinkSinkEntry {
    bool used;
    uint32_t id;
    uint32_t serial;
    char name[256];
    char description[256];
    uint32_t rate;
    int32_t priority;
    bool has_mute;
    bool muted;
    bool has_volume;
    float linear_volume;
    uint32_t channels;
    struct pw_node *node;
    struct spa_hook node_listener;
} OinkSinkEntry;

typedef struct OinkSourceEntry {
    bool used;
    uint32_t id;
    char name[256];
    char description[256];
    uint32_t rate;
    uint32_t channels;
    int32_t priority;
    bool is_virtual;
    bool built_in;
    struct pw_node *node;
    struct spa_hook node_listener;
} OinkSourceEntry;

typedef struct OinkLinkEntry {
    bool used;
    uint32_t id;
    uint32_t output_node;
    uint32_t input_node;
} OinkLinkEntry;

typedef struct OinkMetadataBinding {
    uint32_t id;
    struct pw_metadata *proxy;
    struct spa_hook listener;
} OinkMetadataBinding;

typedef struct OinkRegistrySnapshotNode {
    char name[256];
    char description[256];
    uint32_t rate;
    int32_t priority;
    bool is_default;
    bool muted;
    float linear_volume;
    bool has_controls;
} OinkRegistrySnapshotNode;

static struct {
    pthread_mutex_t start_mu;
    pthread_mutex_t state_mu;
    pthread_cond_t sync_cv;
    bool started;
    bool healthy;
    bool sync_done;
    int core_sync_seq;
    char error[256];

    struct pw_thread_loop *loop;
    struct pw_context *context;
    struct pw_core *core;
    struct pw_registry *registry;
    struct pw_impl_module *virtual_mic_module;
    struct spa_hook core_listener;
    struct spa_hook registry_listener;

    OinkSinkEntry sinks[OINK_MAX_SINKS];
    OinkSourceEntry sources[OINK_MAX_SOURCES];
    OinkLinkEntry links[OINK_MAX_LINKS];
    OinkMetadataBinding default_meta;
    char default_sink[256];
    char configured_default_sink[256];
    char default_source[256];
    char configured_default_source[256];

    atomic_uint_fast64_t devices_generation;
    atomic_uint_fast64_t service_generation;
    atomic_uint_fast64_t controls_generation;
    atomic_uint_fast64_t demand_epoch;
    atomic_bool demand_active;
    void (*wake_devices)(void);
    void (*wake_controls)(void);
    void (*wake_demand)(void);
} g_reg = {
    .start_mu = PTHREAD_MUTEX_INITIALIZER,
    .state_mu = PTHREAD_MUTEX_INITIALIZER,
    .sync_cv = PTHREAD_COND_INITIALIZER,
    .devices_generation = 1,
    .service_generation = 1,
    .controls_generation = 1,
    .demand_epoch = 1,
};

static bool parse_json_name_field(const char *json, char *out, size_t cap) {
    if (!json || !json[0] || cap == 0) {
        return false;
    }
    struct spa_json it[2];
    if (spa_json_begin_object(&it[0], json, strlen(json)) <= 0) {
        return false;
    }
    char key[64];
    while (spa_json_get_string(&it[0], key, sizeof(key)) > 0) {
        if (strcmp(key, "name") == 0) {
            if (spa_json_get_string(&it[0], out, (int)cap) > 0) {
                return true;
            }
            return false;
        }
        const char *val = NULL;
        int len = spa_json_next(&it[0], &val);
        if (len <= 0) {
            break;
        }
        if (spa_json_is_container(val, len)) {
            spa_json_enter(&it[0], &it[1]);
        }
    }
    return false;
}

static void notify_devices_changed_locked(void) {
    atomic_fetch_add(&g_reg.devices_generation, 1);
    void (*wake)(void) = g_reg.wake_devices;
    if (wake) {
        wake();
    }
}

static void notify_controls_changed_locked(void) {
    atomic_fetch_add(&g_reg.controls_generation, 1);
    void (*wake)(void) = g_reg.wake_controls;
    if (wake) {
        wake();
    }
}

static void notify_demand_changed_locked(void) {
    void (*wake)(void) = g_reg.wake_demand;
    if (wake) {
        wake();
    }
}

static uint32_t find_sink_id_by_name_locked(const char *name) {
    for (size_t i = 0; i < OINK_MAX_SINKS; i++) {
        if (g_reg.sinks[i].used && strcmp(g_reg.sinks[i].name, name) == 0) {
            return g_reg.sinks[i].id;
        }
    }
    return 0;
}

static uint32_t find_source_id_by_name_locked(const char *name) {
    for (size_t i = 0; i < OINK_MAX_SOURCES; i++) {
        if (g_reg.sources[i].used && strcmp(g_reg.sources[i].name, name) == 0) {
            return g_reg.sources[i].id;
        }
    }
    return 0;
}

static void recompute_virtual_mic_demand_locked(void) {
    uint32_t input_id = find_source_id_by_name_locked(OINK_MIC_INPUT_NAME);
    uint32_t feed_id = find_sink_id_by_name_locked(OINK_MIC_FEED_NAME);
    bool active = false;
    if (input_id != 0) {
        for (size_t i = 0; i < OINK_MAX_LINKS; i++) {
            const OinkLinkEntry *l = &g_reg.links[i];
            if (l->used && l->output_node == input_id && l->input_node != feed_id) {
                active = true;
                break;
            }
        }
    }
    bool prev = atomic_exchange(&g_reg.demand_active, active);
    if (prev != active) {
        atomic_fetch_add(&g_reg.demand_epoch, 1);
        notify_demand_changed_locked();
    }
}

static const char *resolved_default_sink_locked(void) {
    if (g_reg.default_sink[0] != '\0' && strcmp(g_reg.default_sink, OINK_MIC_FEED_NAME) != 0) {
        return g_reg.default_sink;
    }
    if (g_reg.configured_default_sink[0] != '\0' && strcmp(g_reg.configured_default_sink, OINK_MIC_FEED_NAME) != 0) {
        return g_reg.configured_default_sink;
    }
    const char *best = NULL;
    int32_t best_prio = INT32_MIN;
    for (size_t i = 0; i < OINK_MAX_SINKS; i++) {
        if (g_reg.sinks[i].used &&
            strcmp(g_reg.sinks[i].name, OINK_MIC_FEED_NAME) != 0 &&
            g_reg.sinks[i].priority >= best_prio) {
            best_prio = g_reg.sinks[i].priority;
            best = g_reg.sinks[i].name;
        }
    }
    return best ? best : "";
}

static const char *resolved_default_source_locked(void) {
    if (g_reg.default_source[0] != '\0') {
        return g_reg.default_source;
    }
    if (g_reg.configured_default_source[0] != '\0') {
        return g_reg.configured_default_source;
    }
    const char *best = NULL;
    int32_t best_prio = INT32_MIN;
    for (size_t i = 0; i < OINK_MAX_SOURCES; i++) {
        if (g_reg.sources[i].used && !g_reg.sources[i].is_virtual && g_reg.sources[i].priority >= best_prio) {
            best_prio = g_reg.sources[i].priority;
            best = g_reg.sources[i].name;
        }
    }
    return best ? best : "";
}

static void sink_clear_proxy(OinkSinkEntry *entry) {
    if (entry->node) {
        spa_hook_remove(&entry->node_listener);
        pw_proxy_destroy((struct pw_proxy *)entry->node);
        entry->node = NULL;
    }
    memset(&entry->node_listener, 0, sizeof(entry->node_listener));
}

static void clear_default_meta(void) {
    if (g_reg.default_meta.proxy) {
        spa_hook_remove(&g_reg.default_meta.listener);
        pw_proxy_destroy((struct pw_proxy *)g_reg.default_meta.proxy);
        g_reg.default_meta.proxy = NULL;
        g_reg.default_meta.id = 0;
    }
    memset(&g_reg.default_meta.listener, 0, sizeof(g_reg.default_meta.listener));
}

static void on_node_info(void *data, const struct pw_node_info *info) {
    OinkSinkEntry *entry = (OinkSinkEntry *)data;
    if (!info || !entry->used) {
        return;
    }
    bool dev_changed = false;
    pthread_mutex_lock(&g_reg.state_mu);
    if (info->props) {
        const char *desc = spa_dict_lookup(info->props, PW_KEY_NODE_DESCRIPTION);
        if (!desc || !desc[0]) {
            desc = spa_dict_lookup(info->props, PW_KEY_NODE_NICK);
        }
        if (desc && desc[0] && strcmp(entry->description, desc) != 0) {
            snprintf(entry->description, sizeof(entry->description), "%s", desc);
            dev_changed = true;
        }
        const char *rate_str = spa_dict_lookup(info->props, "audio.rate");
        if (rate_str && rate_str[0]) {
            unsigned long parsed = strtoul(rate_str, NULL, 10);
            if (parsed > 0 && parsed <= 768000 && entry->rate != (uint32_t)parsed) {
                entry->rate = (uint32_t)parsed;
            }
        }
        const char *prio_str = spa_dict_lookup(info->props, PW_KEY_PRIORITY_SESSION);
        if (prio_str && prio_str[0]) {
            entry->priority = (int32_t)strtol(prio_str, NULL, 10);
        }
    }
    if (dev_changed) {
        notify_devices_changed_locked();
    }
    pthread_mutex_unlock(&g_reg.state_mu);
}

static void on_node_param(
    void *data,
    int seq,
    uint32_t id,
    uint32_t index,
    uint32_t next,
    const struct spa_pod *param
) {
    (void)seq;
    (void)index;
    (void)next;
    OinkSinkEntry *entry = (OinkSinkEntry *)data;
    if (!param || !entry->used) {
        return;
    }
    if (id == SPA_PARAM_EnumFormat && spa_pod_is_object_type(param, SPA_TYPE_OBJECT_Format)) {
        struct spa_audio_info_raw raw;
        memset(&raw, 0, sizeof(raw));
        if (spa_format_audio_raw_parse(param, &raw) >= 0 && raw.rate > 0) {
            pthread_mutex_lock(&g_reg.state_mu);
            if (entry->rate == 0) {
                entry->rate = raw.rate;
            }
            if (entry->channels == 0 && raw.channels > 0 && raw.channels <= OINK_MAX_CHANNELS) {
                entry->channels = raw.channels;
            }
            pthread_mutex_unlock(&g_reg.state_mu);
        }
        return;
    }
    if (id != SPA_PARAM_Props || !spa_pod_is_object_type(param, SPA_TYPE_OBJECT_Props)) {
        return;
    }
    const struct spa_pod_object *obj = (const struct spa_pod_object *)param;
    const struct spa_pod_prop *prop = NULL;
    bool got_mute = false;
    bool muted = false;
    bool got_chvol = false;
    float linear_chvol = 1.0f;
    uint32_t n_ch = 0;
    bool got_scalar_vol = false;
    float linear_scalar = 1.0f;

    SPA_POD_OBJECT_FOREACH(obj, prop) {
        if (prop->key == SPA_PROP_mute) {
            if (spa_pod_get_bool(&prop->value, &muted) == 0) {
                got_mute = true;
            }
        } else if (prop->key == SPA_PROP_channelVolumes) {
            if (spa_pod_is_array(&prop->value) &&
                SPA_POD_ARRAY_VALUE_TYPE(&prop->value) == SPA_TYPE_Float) {
                uint32_t n_vals = 0;
                const float *vals = spa_pod_get_array(&prop->value, &n_vals);
                if (vals && n_vals > 0) {
                    float sum = 0.0f;
                    uint32_t count = n_vals > OINK_MAX_CHANNELS ? OINK_MAX_CHANNELS : n_vals;
                    for (uint32_t i = 0; i < count; i++) {
                        float v = vals[i];
                        if (!isfinite(v) || v < 0.0f) {
                            v = 0.0f;
                        }
                        sum += v;
                    }
                    linear_chvol = sum / (float)count;
                    n_ch = count;
                    got_chvol = true;
                }
            }
        } else if (prop->key == SPA_PROP_volume) {
            float v = 1.0f;
            if (spa_pod_get_float(&prop->value, &v) == 0 && isfinite(v) && v >= 0.0f) {
                linear_scalar = v;
                got_scalar_vol = true;
            }
        }
    }

    if (!got_mute && !got_chvol && !got_scalar_vol) {
        return;
    }
    pthread_mutex_lock(&g_reg.state_mu);
    bool changed = false;
    if (got_mute && (!entry->has_mute || entry->muted != muted)) {
        entry->has_mute = true;
        entry->muted = muted;
        changed = true;
    }
    if (got_chvol) {
        if (!entry->has_volume || fabsf(entry->linear_volume - linear_chvol) > 1e-4f) {
            changed = true;
        }
        entry->has_volume = true;
        entry->linear_volume = linear_chvol;
        entry->channels = n_ch;
    } else if (got_scalar_vol && !entry->has_volume) {
        entry->has_volume = true;
        entry->linear_volume = linear_scalar;
        changed = true;
    }
    if (changed) {
        notify_controls_changed_locked();
    }
    pthread_mutex_unlock(&g_reg.state_mu);
}

static const struct pw_node_events g_node_events = {
    PW_VERSION_NODE_EVENTS,
    .info = on_node_info,
    .param = on_node_param,
};

static void source_clear_proxy(OinkSourceEntry *entry) {
    if (entry->node) {
        spa_hook_remove(&entry->node_listener);
        pw_proxy_destroy((struct pw_proxy *)entry->node);
        entry->node = NULL;
    }
    memset(&entry->node_listener, 0, sizeof(entry->node_listener));
}

static void on_source_node_info(void *data, const struct pw_node_info *info) {
    OinkSourceEntry *entry = (OinkSourceEntry *)data;
    if (!info || !entry->used || !info->props) {
        return;
    }
    bool dev_changed = false;
    pthread_mutex_lock(&g_reg.state_mu);
    const char *desc = spa_dict_lookup(info->props, PW_KEY_NODE_DESCRIPTION);
    if (!desc || !desc[0]) {
        desc = spa_dict_lookup(info->props, PW_KEY_NODE_NICK);
    }
    if (desc && desc[0] && strcmp(entry->description, desc) != 0) {
        snprintf(entry->description, sizeof(entry->description), "%s", desc);
        dev_changed = true;
    }
    const char *prio_str = spa_dict_lookup(info->props, PW_KEY_PRIORITY_SESSION);
    if (prio_str && prio_str[0]) {
        entry->priority = (int32_t)strtol(prio_str, NULL, 10);
    }
    if (dev_changed) {
        notify_devices_changed_locked();
    }
    pthread_mutex_unlock(&g_reg.state_mu);
}

static void on_source_node_param(
    void *data,
    int seq,
    uint32_t id,
    uint32_t index,
    uint32_t next,
    const struct spa_pod *param
) {
    (void)seq;
    (void)index;
    (void)next;
    OinkSourceEntry *entry = (OinkSourceEntry *)data;
    if (!param || !entry->used) {
        return;
    }
    if (id == SPA_PARAM_EnumFormat && spa_pod_is_object_type(param, SPA_TYPE_OBJECT_Format)) {
        struct spa_audio_info_raw raw;
        memset(&raw, 0, sizeof(raw));
        if (spa_format_audio_raw_parse(param, &raw) >= 0 && raw.rate > 0) {
            pthread_mutex_lock(&g_reg.state_mu);
            if (entry->rate == 0) {
                entry->rate = raw.rate;
            }
            if (entry->channels == 0 && raw.channels > 0 && raw.channels <= OINK_MAX_CHANNELS) {
                entry->channels = raw.channels;
            }
            pthread_mutex_unlock(&g_reg.state_mu);
        }
    }
}

static const struct pw_node_events g_source_node_events = {
    PW_VERSION_NODE_EVENTS,
    .info = on_source_node_info,
    .param = on_source_node_param,
};

static int on_metadata_property(
    void *data,
    uint32_t subject,
    const char *key,
    const char *type,
    const char *value
) {
    (void)data;
    (void)type;
    if (subject != PW_ID_CORE || !key) {
        return 0;
    }
    bool is_sink_active = strcmp(key, "default.audio.sink") == 0;
    bool is_sink_conf = strcmp(key, "default.configured.audio.sink") == 0;
    bool is_src_active = strcmp(key, "default.audio.source") == 0;
    bool is_src_conf = strcmp(key, "default.configured.audio.source") == 0;
    if (!is_sink_active && !is_sink_conf && !is_src_active && !is_src_conf) {
        return 0;
    }
    char parsed[256] = {0};
    if (value && value[0]) {
        if (!parse_json_name_field(value, parsed, sizeof(parsed))) {
            snprintf(parsed, sizeof(parsed), "%s", value);
        }
    }
    pthread_mutex_lock(&g_reg.state_mu);
    if (is_sink_active || is_sink_conf) {
        char prev[256];
        snprintf(prev, sizeof(prev), "%s", resolved_default_sink_locked());
        if (is_sink_active) {
            snprintf(g_reg.default_sink, sizeof(g_reg.default_sink), "%s", parsed);
        } else {
            snprintf(g_reg.configured_default_sink, sizeof(g_reg.configured_default_sink), "%s", parsed);
        }
        if (strcmp(prev, resolved_default_sink_locked()) != 0) {
            notify_devices_changed_locked();
            notify_controls_changed_locked();
        }
    } else {
        char prev[256];
        snprintf(prev, sizeof(prev), "%s", resolved_default_source_locked());
        if (is_src_active) {
            snprintf(g_reg.default_source, sizeof(g_reg.default_source), "%s", parsed);
        } else {
            snprintf(g_reg.configured_default_source, sizeof(g_reg.configured_default_source), "%s", parsed);
        }
        if (strcmp(prev, resolved_default_source_locked()) != 0) {
            notify_devices_changed_locked();
        }
    }
    pthread_mutex_unlock(&g_reg.state_mu);
    return 0;
}

static const struct pw_metadata_events g_metadata_events = {
    PW_VERSION_METADATA_EVENTS,
    .property = on_metadata_property,
};

static void register_source_node(uint32_t id, const struct spa_dict *props, const char *name, const char *desc, int32_t priority, const char *media_class) {
    const char *v_str = spa_dict_lookup(props, PW_KEY_NODE_VIRTUAL);
    bool is_virtual = (v_str && strcmp(v_str, "true") == 0)
        || strcmp(media_class, "Audio/Source/Virtual") == 0
        || strcmp(name, OINK_MIC_INPUT_NAME) == 0;
    const char *bus = spa_dict_lookup(props, PW_KEY_DEVICE_BUS);
    bool built_in = !is_virtual && bus && strcmp(bus, "pci") == 0;

    pthread_mutex_lock(&g_reg.state_mu);
    OinkSourceEntry *slot = NULL;
    for (size_t i = 0; i < OINK_MAX_SOURCES; i++) {
        if (g_reg.sources[i].used && g_reg.sources[i].id == id) {
            slot = &g_reg.sources[i];
            break;
        }
        if (!g_reg.sources[i].used && !slot) {
            slot = &g_reg.sources[i];
        }
    }
    if (!slot) {
        pthread_mutex_unlock(&g_reg.state_mu);
        return;
    }
    if (slot->used) {
        source_clear_proxy(slot);
    }
    memset(slot, 0, sizeof(*slot));
    slot->used = true;
    slot->id = id;
    slot->priority = priority;
    slot->is_virtual = is_virtual;
    slot->built_in = built_in;
    slot->channels = 0;
    snprintf(slot->name, sizeof(slot->name), "%s", name);
    snprintf(slot->description, sizeof(slot->description), "%s", desc);
    notify_devices_changed_locked();
    recompute_virtual_mic_demand_locked();
    pthread_mutex_unlock(&g_reg.state_mu);

    struct pw_node *node = (struct pw_node *)pw_registry_bind(
        g_reg.registry, id, PW_TYPE_INTERFACE_Node, PW_VERSION_NODE, 0);
    if (node) {
        slot->node = node;
        pw_node_add_listener(node, &slot->node_listener, &g_source_node_events, slot);
        pw_node_enum_params(node, 0, SPA_PARAM_EnumFormat, 0, 4, NULL);
        if (g_reg.core && g_reg.sync_done) {
            pw_core_sync(g_reg.core, PW_ID_CORE, 0);
        }
    }
}

static void on_registry_global(
    void *data,
    uint32_t id,
    uint32_t permissions,
    const char *type,
    uint32_t version,
    const struct spa_dict *props
) {
    (void)data;
    (void)permissions;
    (void)version;
    if (!type || !props) {
        return;
    }
    if (strcmp(type, PW_TYPE_INTERFACE_Metadata) == 0) {
        const char *mname = spa_dict_lookup(props, PW_KEY_METADATA_NAME);
        if (mname && strcmp(mname, "default") == 0) {
            clear_default_meta();
            struct pw_metadata *proxy = (struct pw_metadata *)pw_registry_bind(
                g_reg.registry, id, PW_TYPE_INTERFACE_Metadata, PW_VERSION_METADATA, 0);
            if (proxy) {
                g_reg.default_meta.id = id;
                g_reg.default_meta.proxy = proxy;
                pw_metadata_add_listener(proxy, &g_reg.default_meta.listener, &g_metadata_events, NULL);
            }
        }
        return;
    }
    if (strcmp(type, PW_TYPE_INTERFACE_Link) == 0) {
        const char *out_str = spa_dict_lookup(props, PW_KEY_LINK_OUTPUT_NODE);
        const char *in_str = spa_dict_lookup(props, PW_KEY_LINK_INPUT_NODE);
        uint32_t out_node = out_str ? (uint32_t)strtoul(out_str, NULL, 10) : 0;
        uint32_t in_node = in_str ? (uint32_t)strtoul(in_str, NULL, 10) : 0;
        pthread_mutex_lock(&g_reg.state_mu);
        OinkLinkEntry *slot = NULL;
        for (size_t i = 0; i < OINK_MAX_LINKS; i++) {
            if (g_reg.links[i].used && g_reg.links[i].id == id) {
                slot = &g_reg.links[i];
                break;
            }
            if (!g_reg.links[i].used && !slot) {
                slot = &g_reg.links[i];
            }
        }
        if (slot) {
            slot->used = true;
            slot->id = id;
            slot->output_node = out_node;
            slot->input_node = in_node;
            recompute_virtual_mic_demand_locked();
        }
        pthread_mutex_unlock(&g_reg.state_mu);
        return;
    }
    if (strcmp(type, PW_TYPE_INTERFACE_Node) != 0) {
        return;
    }
    const char *media_class = spa_dict_lookup(props, PW_KEY_MEDIA_CLASS);
    if (!media_class) {
        return;
    }
    bool is_sink = strcmp(media_class, "Audio/Sink") == 0;
    bool is_source = strcmp(media_class, "Audio/Source") == 0 || strcmp(media_class, "Audio/Source/Virtual") == 0;
    if (!is_sink && !is_source) {
        return;
    }
    const char *name = spa_dict_lookup(props, PW_KEY_NODE_NAME);
    if (!name || !name[0]) {
        return;
    }
    const char *desc = spa_dict_lookup(props, PW_KEY_NODE_DESCRIPTION);
    if (!desc || !desc[0]) {
        desc = spa_dict_lookup(props, PW_KEY_NODE_NICK);
    }
    if (!desc || !desc[0]) {
        desc = name;
    }
    const char *prio_str = spa_dict_lookup(props, PW_KEY_PRIORITY_SESSION);
    int32_t priority = prio_str ? (int32_t)strtol(prio_str, NULL, 10) : 0;

    if (is_source) {
        register_source_node(id, props, name, desc, priority, media_class);
        return;
    }
    const char *serial_str = spa_dict_lookup(props, PW_KEY_OBJECT_SERIAL);
    uint32_t serial = serial_str ? (uint32_t)strtoul(serial_str, NULL, 10) : 0;

    pthread_mutex_lock(&g_reg.state_mu);
    OinkSinkEntry *slot = NULL;
    for (size_t i = 0; i < OINK_MAX_SINKS; i++) {
        if (g_reg.sinks[i].used && g_reg.sinks[i].id == id) {
            slot = &g_reg.sinks[i];
            break;
        }
        if (!g_reg.sinks[i].used && !slot) {
            slot = &g_reg.sinks[i];
        }
    }
    if (!slot) {
        pthread_mutex_unlock(&g_reg.state_mu);
        return;
    }
    if (slot->used) {
        sink_clear_proxy(slot);
    }
    memset(slot, 0, sizeof(*slot));
    slot->used = true;
    slot->id = id;
    slot->serial = serial;
    slot->priority = priority;
    slot->linear_volume = 1.0f;
    slot->channels = OINK_DEFAULT_CHANNELS;
    snprintf(slot->name, sizeof(slot->name), "%s", name);
    snprintf(slot->description, sizeof(slot->description), "%s", desc);
    notify_devices_changed_locked();
    recompute_virtual_mic_demand_locked();
    pthread_mutex_unlock(&g_reg.state_mu);

    struct pw_node *node = (struct pw_node *)pw_registry_bind(
        g_reg.registry, id, PW_TYPE_INTERFACE_Node, PW_VERSION_NODE, 0);
    if (node) {
        slot->node = node;
        pw_node_add_listener(node, &slot->node_listener, &g_node_events, slot);
        uint32_t ids[1] = { SPA_PARAM_Props };
        pw_node_subscribe_params(node, ids, 1);
        pw_node_enum_params(node, 0, SPA_PARAM_Props, 0, UINT32_MAX, NULL);
        pw_node_enum_params(node, 0, SPA_PARAM_EnumFormat, 0, 4, NULL);
        if (g_reg.core && g_reg.sync_done) {
            pw_core_sync(g_reg.core, PW_ID_CORE, 0);
        }
    }
}

static void on_registry_global_remove(void *data, uint32_t id) {
    (void)data;
    if (g_reg.default_meta.proxy && g_reg.default_meta.id == id) {
        clear_default_meta();
        pthread_mutex_lock(&g_reg.state_mu);
        g_reg.default_sink[0] = '\0';
        g_reg.configured_default_sink[0] = '\0';
        g_reg.default_source[0] = '\0';
        g_reg.configured_default_source[0] = '\0';
        notify_devices_changed_locked();
        notify_controls_changed_locked();
        pthread_mutex_unlock(&g_reg.state_mu);
        return;
    }
    pthread_mutex_lock(&g_reg.state_mu);
    for (size_t i = 0; i < OINK_MAX_LINKS; i++) {
        if (g_reg.links[i].used && g_reg.links[i].id == id) {
            memset(&g_reg.links[i], 0, sizeof(g_reg.links[i]));
            recompute_virtual_mic_demand_locked();
            pthread_mutex_unlock(&g_reg.state_mu);
            return;
        }
    }
    for (size_t i = 0; i < OINK_MAX_SOURCES; i++) {
        if (g_reg.sources[i].used && g_reg.sources[i].id == id) {
            source_clear_proxy(&g_reg.sources[i]);
            memset(&g_reg.sources[i], 0, sizeof(g_reg.sources[i]));
            notify_devices_changed_locked();
            recompute_virtual_mic_demand_locked();
            pthread_mutex_unlock(&g_reg.state_mu);
            return;
        }
    }
    for (size_t i = 0; i < OINK_MAX_SINKS; i++) {
        if (g_reg.sinks[i].used && g_reg.sinks[i].id == id) {
            sink_clear_proxy(&g_reg.sinks[i]);
            memset(&g_reg.sinks[i], 0, sizeof(g_reg.sinks[i]));
            notify_devices_changed_locked();
            notify_controls_changed_locked();
            recompute_virtual_mic_demand_locked();
            pthread_mutex_unlock(&g_reg.state_mu);
            return;
        }
    }
    pthread_mutex_unlock(&g_reg.state_mu);
}

static const struct pw_registry_events g_registry_events = {
    PW_VERSION_REGISTRY_EVENTS,
    .global = on_registry_global,
    .global_remove = on_registry_global_remove,
};

static void on_reg_core_done(void *data, uint32_t id, int seq) {
    (void)data;
    if (id != PW_ID_CORE) {
        return;
    }
    pthread_mutex_lock(&g_reg.state_mu);
    if (seq == g_reg.core_sync_seq) {
        g_reg.sync_done = true;
        pthread_cond_broadcast(&g_reg.sync_cv);
    }
    pthread_mutex_unlock(&g_reg.state_mu);
}

static void on_reg_core_error(void *data, uint32_t id, int seq, int res, const char *message) {
    (void)data;
    (void)seq;
    if (id != PW_ID_CORE) {
        return;
    }
    pthread_mutex_lock(&g_reg.state_mu);
    g_reg.healthy = false;
    g_reg.sync_done = true;
    snprintf(g_reg.error, sizeof(g_reg.error), "PipeWire core error (%d): %s", res, message ? message : "unknown");
    atomic_fetch_add(&g_reg.service_generation, 1);
    notify_devices_changed_locked();
    notify_controls_changed_locked();
    pthread_cond_broadcast(&g_reg.sync_cv);
    pthread_mutex_unlock(&g_reg.state_mu);
}

static const struct pw_core_events g_reg_core_events = {
    PW_VERSION_CORE_EVENTS,
    .done = on_reg_core_done,
    .error = on_reg_core_error,
};

void oink_linux_audio_set_device_wake(void (*wake)(void)) {
    pthread_mutex_lock(&g_reg.state_mu);
    g_reg.wake_devices = wake;
    pthread_mutex_unlock(&g_reg.state_mu);
}

void oink_linux_audio_set_controls_wake(void (*wake)(void)) {
    pthread_mutex_lock(&g_reg.state_mu);
    g_reg.wake_controls = wake;
    pthread_mutex_unlock(&g_reg.state_mu);
}

uint64_t oink_linux_audio_devices_generation(void) {
    return atomic_load(&g_reg.devices_generation);
}

uint64_t oink_linux_audio_service_generation(void) {
    return atomic_load(&g_reg.service_generation);
}

uint64_t oink_linux_audio_controls_generation(void) {
    return atomic_load(&g_reg.controls_generation);
}

void oink_linux_audio_devices_invalidate(void) {
    atomic_fetch_add(&g_reg.devices_generation, 1);
}

void oink_linux_audio_set_demand_wake(void (*wake)(void)) {
    pthread_mutex_lock(&g_reg.state_mu);
    g_reg.wake_demand = wake;
    pthread_mutex_unlock(&g_reg.state_mu);
}

static void reg_stop_and_reset_locked(void) {
    if (g_reg.loop) {
        pw_thread_loop_stop(g_reg.loop);
    }
    if (g_reg.virtual_mic_module) {
        pw_impl_module_destroy(g_reg.virtual_mic_module);
        g_reg.virtual_mic_module = NULL;
    }
    for (size_t i = 0; i < OINK_MAX_SINKS; i++) {
        if (g_reg.sinks[i].used) {
            sink_clear_proxy(&g_reg.sinks[i]);
        }
        memset(&g_reg.sinks[i], 0, sizeof(g_reg.sinks[i]));
    }
    for (size_t i = 0; i < OINK_MAX_SOURCES; i++) {
        if (g_reg.sources[i].used) {
            source_clear_proxy(&g_reg.sources[i]);
        }
        memset(&g_reg.sources[i], 0, sizeof(g_reg.sources[i]));
    }
    memset(g_reg.links, 0, sizeof(g_reg.links));
    clear_default_meta();
    if (g_reg.registry) {
        spa_hook_remove(&g_reg.registry_listener);
        pw_proxy_destroy((struct pw_proxy *)g_reg.registry);
        g_reg.registry = NULL;
    }
    if (g_reg.core) {
        spa_hook_remove(&g_reg.core_listener);
        pw_core_disconnect(g_reg.core);
        g_reg.core = NULL;
    }
    if (g_reg.context) {
        pw_context_destroy(g_reg.context);
        g_reg.context = NULL;
    }
    if (g_reg.loop) {
        pw_thread_loop_destroy(g_reg.loop);
        g_reg.loop = NULL;
    }
    pthread_mutex_lock(&g_reg.state_mu);
    g_reg.started = false;
    g_reg.healthy = false;
    g_reg.sync_done = false;
    g_reg.default_sink[0] = '\0';
    g_reg.configured_default_sink[0] = '\0';
    g_reg.default_source[0] = '\0';
    g_reg.configured_default_source[0] = '\0';
    atomic_store(&g_reg.demand_active, false);
    pthread_mutex_unlock(&g_reg.state_mu);
}

int oink_linux_audio_ensure_registry(char *error, size_t error_cap) {
    init_pipewire();
    pthread_mutex_lock(&g_reg.start_mu);
    pthread_mutex_lock(&g_reg.state_mu);
    bool active = g_reg.started && g_reg.healthy;
    pthread_mutex_unlock(&g_reg.state_mu);
    if (active) {
        pthread_mutex_unlock(&g_reg.start_mu);
        return 0;
    }
    if (g_reg.loop) {
        reg_stop_and_reset_locked();
    }

    g_reg.loop = pw_thread_loop_new("oink-pw-registry", NULL);
    if (!g_reg.loop) {
        write_error(error, error_cap, "create PipeWire registry loop failed");
        pthread_mutex_unlock(&g_reg.start_mu);
        return -1;
    }
    g_reg.context = pw_context_new(pw_thread_loop_get_loop(g_reg.loop), NULL, 0);
    if (!g_reg.context) {
        reg_stop_and_reset_locked();
        write_error(error, error_cap, "create PipeWire context failed");
        pthread_mutex_unlock(&g_reg.start_mu);
        return -1;
    }
    g_reg.core = pw_context_connect(g_reg.context, NULL, 0);
    if (!g_reg.core) {
        int err = errno;
        reg_stop_and_reset_locked();
        write_error(error, error_cap, "connect PipeWire daemon failed: %s", strerror(err ? err : ECONNREFUSED));
        pthread_mutex_unlock(&g_reg.start_mu);
        return -1;
    }
    pw_core_add_listener(g_reg.core, &g_reg.core_listener, &g_reg_core_events, NULL);
    g_reg.registry = pw_core_get_registry(g_reg.core, PW_VERSION_REGISTRY, 0);
    if (!g_reg.registry) {
        reg_stop_and_reset_locked();
        write_error(error, error_cap, "query PipeWire registry failed");
        pthread_mutex_unlock(&g_reg.start_mu);
        return -1;
    }
    pw_registry_add_listener(g_reg.registry, &g_reg.registry_listener, &g_registry_events, NULL);

    pthread_mutex_lock(&g_reg.state_mu);
    g_reg.started = true;
    g_reg.healthy = true;
    g_reg.sync_done = false;
    g_reg.error[0] = '\0';
    g_reg.core_sync_seq = pw_core_sync(g_reg.core, PW_ID_CORE, 0);
    pthread_mutex_unlock(&g_reg.state_mu);

    if (pw_thread_loop_start(g_reg.loop) < 0) {
        reg_stop_and_reset_locked();
        write_error(error, error_cap, "start PipeWire registry loop failed");
        pthread_mutex_unlock(&g_reg.start_mu);
        return -1;
    }

    struct timespec deadline;
    add_ms_to_realtime_timespec(&deadline, 1500);
    pthread_mutex_lock(&g_reg.state_mu);
    while (!g_reg.sync_done && g_reg.healthy) {
        if (pthread_cond_timedwait(&g_reg.sync_cv, &g_reg.state_mu, &deadline) == ETIMEDOUT) {
            break;
        }
    }
    if (!g_reg.healthy) {
        write_error(error, error_cap, "%s", g_reg.error[0] ? g_reg.error : "PipeWire registry error");
        pthread_mutex_unlock(&g_reg.state_mu);
        reg_stop_and_reset_locked();
        pthread_mutex_unlock(&g_reg.start_mu);
        return -1;
    }
    /* Second sync ensures initial node enum_params replies arrived. */
    pthread_mutex_unlock(&g_reg.state_mu);
    pw_thread_loop_lock(g_reg.loop);
    pthread_mutex_lock(&g_reg.state_mu);
    g_reg.sync_done = false;
    g_reg.core_sync_seq = pw_core_sync(g_reg.core, PW_ID_CORE, 0);
    pthread_mutex_unlock(&g_reg.state_mu);
    pw_thread_loop_unlock(g_reg.loop);

    add_ms_to_realtime_timespec(&deadline, 500);
    pthread_mutex_lock(&g_reg.state_mu);
    while (!g_reg.sync_done && g_reg.healthy) {
        if (pthread_cond_timedwait(&g_reg.sync_cv, &g_reg.state_mu, &deadline) == ETIMEDOUT) {
            break;
        }
    }
    pthread_mutex_unlock(&g_reg.state_mu);
    pthread_mutex_unlock(&g_reg.start_mu);
    return 0;
}

typedef struct OinkSinkInfo {
    char name[256];
    char description[256];
    uint32_t sample_rate;
    bool is_default;
    bool muted;
    float linear_volume;
    bool has_controls;
} OinkSinkInfo;

int oink_linux_audio_list_sinks(OinkSinkInfo *out, size_t capacity, size_t *count_out, char *error, size_t error_cap) {
    if (!count_out) {
        return -1;
    }
    *count_out = 0;
    if (oink_linux_audio_ensure_registry(error, error_cap) != 0) {
        return -1;
    }
    pthread_mutex_lock(&g_reg.state_mu);
    if (!g_reg.healthy) {
        write_error(error, error_cap, "%s", g_reg.error[0] ? g_reg.error : "PipeWire disconnected");
        pthread_mutex_unlock(&g_reg.state_mu);
        return -1;
    }
    const char *def = resolved_default_sink_locked();
    size_t count = 0;
    for (size_t i = 0; i < OINK_MAX_SINKS; i++) {
        const OinkSinkEntry *s = &g_reg.sinks[i];
        if (!s->used || strcmp(s->name, OINK_MIC_FEED_NAME) == 0) {
            continue;
        }
        if (out && count < capacity) {
            OinkSinkInfo *dst = &out[count];
            memset(dst, 0, sizeof(*dst));
            snprintf(dst->name, sizeof(dst->name), "%s", s->name);
            snprintf(dst->description, sizeof(dst->description), "%s", s->description);
            dst->sample_rate = s->rate ? s->rate : OINK_DEFAULT_RATE;
            dst->is_default = (def[0] != '\0' && strcmp(def, s->name) == 0);
            dst->muted = s->muted;
            dst->linear_volume = s->linear_volume;
            dst->has_controls = s->has_mute && s->has_volume;
        }
        count++;
    }
    pthread_mutex_unlock(&g_reg.state_mu);
    *count_out = count;
    return 0;
}

int oink_linux_audio_default_sink(char *name_out, size_t name_cap, uint32_t *rate_out, char *error, size_t error_cap) {
    if (!name_out || name_cap == 0) {
        return -1;
    }
    name_out[0] = '\0';
    if (oink_linux_audio_ensure_registry(error, error_cap) != 0) {
        return -1;
    }
    pthread_mutex_lock(&g_reg.state_mu);
    const char *def = resolved_default_sink_locked();
    if (!def || !def[0]) {
        pthread_mutex_unlock(&g_reg.state_mu);
        write_error(error, error_cap, "no default audio output");
        return -1;
    }
    snprintf(name_out, name_cap, "%s", def);
    uint32_t rate = OINK_DEFAULT_RATE;
    for (size_t i = 0; i < OINK_MAX_SINKS; i++) {
        if (g_reg.sinks[i].used && strcmp(g_reg.sinks[i].name, def) == 0) {
            if (g_reg.sinks[i].rate > 0) {
                rate = g_reg.sinks[i].rate;
            }
            break;
        }
    }
    pthread_mutex_unlock(&g_reg.state_mu);
    if (rate_out) {
        *rate_out = rate;
    }
    return 0;
}

int oink_linux_audio_read_endpoint(
    const char *sink_name,
    bool *muted_out,
    float *linear_volume_out,
    bool *present_out,
    char *error,
    size_t error_cap
) {
    if (!sink_name || !sink_name[0] || !present_out) {
        return -1;
    }
    *present_out = false;
    if (oink_linux_audio_ensure_registry(error, error_cap) != 0) {
        return -1;
    }
    pthread_mutex_lock(&g_reg.state_mu);
    for (size_t i = 0; i < OINK_MAX_SINKS; i++) {
        const OinkSinkEntry *s = &g_reg.sinks[i];
        if (s->used && strcmp(s->name, sink_name) == 0) {
            if (!s->has_mute || !s->has_volume) {
                pthread_mutex_unlock(&g_reg.state_mu);
                write_error(error, error_cap, "PipeWire sink controls unavailable for %s", sink_name);
                return -2;
            }
            *present_out = true;
            if (muted_out) {
                *muted_out = s->muted;
            }
            if (linear_volume_out) {
                *linear_volume_out = s->linear_volume;
            }
            pthread_mutex_unlock(&g_reg.state_mu);
            return 0;
        }
    }
    pthread_mutex_unlock(&g_reg.state_mu);
    return 0;
}

int oink_linux_audio_write_endpoint(
    const char *sink_name,
    bool set_mute,
    bool muted,
    bool set_volume,
    float linear_volume,
    char *error,
    size_t error_cap
) {
    if (!sink_name || !sink_name[0]) {
        write_error(error, error_cap, "empty PipeWire sink name");
        return -1;
    }
    if (oink_linux_audio_ensure_registry(error, error_cap) != 0) {
        return -1;
    }
    pw_thread_loop_lock(g_reg.loop);
    pthread_mutex_lock(&g_reg.state_mu);
    OinkSinkEntry *target = NULL;
    for (size_t i = 0; i < OINK_MAX_SINKS; i++) {
        if (g_reg.sinks[i].used && strcmp(g_reg.sinks[i].name, sink_name) == 0) {
            target = &g_reg.sinks[i];
            break;
        }
    }
    if (!target || !target->node) {
        pthread_mutex_unlock(&g_reg.state_mu);
        pw_thread_loop_unlock(g_reg.loop);
        write_error(error, error_cap, "PipeWire sink unavailable: %s", sink_name);
        return -2;
    }
    uint32_t n_ch = target->channels > 0 && target->channels <= OINK_MAX_CHANNELS
        ? target->channels
        : OINK_DEFAULT_CHANNELS;
    struct pw_node *node = target->node;
    pthread_mutex_unlock(&g_reg.state_mu);

    uint8_t pod_buf[512];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    struct spa_pod_frame f;
    spa_pod_builder_push_object(&b, &f, SPA_TYPE_OBJECT_Props, SPA_PARAM_Props);
    if (set_mute) {
        spa_pod_builder_prop(&b, SPA_PROP_mute, 0);
        spa_pod_builder_bool(&b, muted);
    }
    if (set_volume) {
        float clamped = isfinite(linear_volume) ? linear_volume : 0.0f;
        if (clamped < 0.0f) {
            clamped = 0.0f;
        } else if (clamped > 1.0f) {
            clamped = 1.0f;
        }
        float vols[OINK_MAX_CHANNELS];
        for (uint32_t i = 0; i < n_ch; i++) {
            vols[i] = clamped;
        }
        spa_pod_builder_prop(&b, SPA_PROP_channelVolumes, 0);
        spa_pod_builder_array(&b, sizeof(float), SPA_TYPE_Float, n_ch, vols);
    }
    const struct spa_pod *param = (const struct spa_pod *)spa_pod_builder_pop(&b, &f);
    int res = pw_node_set_param(node, SPA_PARAM_Props, 0, param);
    if (res < 0) {
        pw_thread_loop_unlock(g_reg.loop);
        write_error(error, error_cap, "pw_node_set_param failed: %d", res);
        return -1;
    }

    pthread_mutex_lock(&g_reg.state_mu);
    g_reg.sync_done = false;
    g_reg.core_sync_seq = pw_core_sync(g_reg.core, PW_ID_CORE, 0);
    pthread_mutex_unlock(&g_reg.state_mu);
    pw_thread_loop_unlock(g_reg.loop);

    struct timespec deadline;
    add_ms_to_realtime_timespec(&deadline, 500);
    pthread_mutex_lock(&g_reg.state_mu);
    while (!g_reg.sync_done && g_reg.healthy) {
        if (pthread_cond_timedwait(&g_reg.sync_cv, &g_reg.state_mu, &deadline) == ETIMEDOUT) {
            break;
        }
    }
    pthread_mutex_unlock(&g_reg.state_mu);
    return 0;
}

/* ============================================================================
 * Microphone Sources & Virtual Microphone (libpipewire-module-loopback)
 * ============================================================================ */

typedef struct OinkSourceInfo {
    char name[256];
    char description[256];
    uint32_t sample_rate;
    uint32_t channels;
    bool is_default;
    bool physical;
    bool built_in;
    bool forwarding_loopback;
} OinkSourceInfo;

static bool is_loopback_source_name(const char *name) {
    return strcmp(name, OINK_MIC_INPUT_NAME) == 0 || strcmp(name, OINK_MIC_FEED_NAME) == 0;
}

int oink_linux_audio_list_sources(
    OinkSourceInfo *out,
    size_t capacity,
    size_t *count_out,
    char *error,
    size_t error_cap
) {
    if (!count_out) {
        return -1;
    }
    *count_out = 0;
    if (oink_linux_audio_ensure_registry(error, error_cap) != 0) {
        return -1;
    }
    pthread_mutex_lock(&g_reg.state_mu);
    if (!g_reg.healthy) {
        write_error(error, error_cap, "%s", g_reg.error[0] ? g_reg.error : "PipeWire disconnected");
        pthread_mutex_unlock(&g_reg.state_mu);
        return -1;
    }
    const char *def = resolved_default_source_locked();
    size_t count = 0;
    for (size_t i = 0; i < OINK_MAX_SOURCES; i++) {
        const OinkSourceEntry *s = &g_reg.sources[i];
        if (!s->used) {
            continue;
        }
        if (out && count < capacity) {
            OinkSourceInfo *dst = &out[count];
            memset(dst, 0, sizeof(*dst));
            snprintf(dst->name, sizeof(dst->name), "%s", s->name);
            snprintf(dst->description, sizeof(dst->description), "%s", s->description);
            dst->sample_rate = s->rate ? s->rate : OINK_DEFAULT_RATE;
            dst->channels = s->channels ? s->channels : 1u;
            dst->is_default = (def[0] != '\0' && strcmp(def, s->name) == 0);
            dst->forwarding_loopback = is_loopback_source_name(s->name);
            dst->physical = !s->is_virtual && !dst->forwarding_loopback;
            dst->built_in = s->built_in;
        }
        count++;
    }
    pthread_mutex_unlock(&g_reg.state_mu);
    *count_out = count;
    return 0;
}

int oink_linux_audio_default_source(
    char *name_out,
    size_t name_cap,
    char *desc_out,
    size_t desc_cap,
    char *error,
    size_t error_cap
) {
    if (!name_out || name_cap == 0) {
        return -1;
    }
    name_out[0] = '\0';
    if (desc_out && desc_cap > 0) {
        desc_out[0] = '\0';
    }
    if (oink_linux_audio_ensure_registry(error, error_cap) != 0) {
        return -1;
    }
    pthread_mutex_lock(&g_reg.state_mu);
    const char *def = resolved_default_source_locked();
    if (!def || !def[0]) {
        pthread_mutex_unlock(&g_reg.state_mu);
        return 0;
    }
    snprintf(name_out, name_cap, "%s", def);
    if (desc_out && desc_cap > 0) {
        snprintf(desc_out, desc_cap, "%s", def);
        for (size_t i = 0; i < OINK_MAX_SOURCES; i++) {
            if (g_reg.sources[i].used && strcmp(g_reg.sources[i].name, def) == 0) {
                snprintf(desc_out, desc_cap, "%s", g_reg.sources[i].description);
                break;
            }
        }
    }
    pthread_mutex_unlock(&g_reg.state_mu);
    return 1;
}

int oink_linux_audio_set_default_source(
    const char *expected_name,
    const char *replacement_name,
    char *error,
    size_t error_cap
) {
    if (!replacement_name || !replacement_name[0]) {
        write_error(error, error_cap, "empty replacement PipeWire source name");
        return -1;
    }
    if (oink_linux_audio_ensure_registry(error, error_cap) != 0) {
        return -1;
    }
    pw_thread_loop_lock(g_reg.loop);
    pthread_mutex_lock(&g_reg.state_mu);
    const char *current = resolved_default_source_locked();
    if (expected_name && expected_name[0] && current[0] && strcmp(current, expected_name) != 0) {
        pthread_mutex_unlock(&g_reg.state_mu);
        pw_thread_loop_unlock(g_reg.loop);
        write_error(error, error_cap, "default PipeWire source changed externally");
        return -1;
    }
    if (!g_reg.default_meta.proxy) {
        pthread_mutex_unlock(&g_reg.state_mu);
        pw_thread_loop_unlock(g_reg.loop);
        write_error(error, error_cap, "PipeWire default metadata object unavailable");
        return -1;
    }
    pthread_mutex_unlock(&g_reg.state_mu);

    char json_val[300];
    snprintf(json_val, sizeof(json_val), "{\"name\":\"%s\"}", replacement_name);
    pw_metadata_set_property(
        g_reg.default_meta.proxy,
        PW_ID_CORE,
        "default.configured.audio.source",
        "Spa:String:JSON",
        json_val
    );
    pw_metadata_set_property(
        g_reg.default_meta.proxy,
        PW_ID_CORE,
        "default.audio.source",
        "Spa:String:JSON",
        json_val
    );

    pthread_mutex_lock(&g_reg.state_mu);
    g_reg.sync_done = false;
    g_reg.core_sync_seq = pw_core_sync(g_reg.core, PW_ID_CORE, 0);
    pthread_mutex_unlock(&g_reg.state_mu);
    pw_thread_loop_unlock(g_reg.loop);

    struct timespec deadline;
    add_ms_to_realtime_timespec(&deadline, 500);
    pthread_mutex_lock(&g_reg.state_mu);
    while (!g_reg.sync_done && g_reg.healthy) {
        if (pthread_cond_timedwait(&g_reg.sync_cv, &g_reg.state_mu, &deadline) == ETIMEDOUT) {
            break;
        }
    }
    pthread_mutex_unlock(&g_reg.state_mu);
    return 0;
}

int oink_linux_audio_ensure_virtual_mic(char *error, size_t error_cap) {
    if (oink_linux_audio_ensure_registry(error, error_cap) != 0) {
        return -1;
    }
    pthread_mutex_lock(&g_reg.state_mu);
    bool both_present = find_sink_id_by_name_locked(OINK_MIC_FEED_NAME) != 0 &&
        find_source_id_by_name_locked(OINK_MIC_INPUT_NAME) != 0;
    pthread_mutex_unlock(&g_reg.state_mu);
    if (both_present) {
        return 0;
    }

    pw_thread_loop_lock(g_reg.loop);
    if (!g_reg.virtual_mic_module) {
        const char *args =
            "{ audio.position = [ FL FR ] "
            "capture.props = { "
            "node.name = \"" OINK_MIC_FEED_NAME "\" "
            "node.description = \"Oink Microphone Feed\" "
            "media.class = \"Audio/Sink\" "
            "node.virtual = true "
            "} "
            "playback.props = { "
            "node.name = \"" OINK_MIC_INPUT_NAME "\" "
            "node.description = \"Oink Microphone\" "
            "media.class = \"Audio/Source\" "
            "node.virtual = true "
            "} }";
        g_reg.virtual_mic_module = pw_context_load_module(
            g_reg.context,
            "libpipewire-module-loopback",
            args,
            NULL
        );
        if (!g_reg.virtual_mic_module) {
            int err = errno;
            pw_thread_loop_unlock(g_reg.loop);
            write_error(
                error,
                error_cap,
                "load libpipewire-module-loopback failed: %s",
                strerror(err ? err : ENOENT)
            );
            return -1;
        }
    }
    pthread_mutex_lock(&g_reg.state_mu);
    g_reg.sync_done = false;
    g_reg.core_sync_seq = pw_core_sync(g_reg.core, PW_ID_CORE, 0);
    pthread_mutex_unlock(&g_reg.state_mu);
    pw_thread_loop_unlock(g_reg.loop);

    for (int attempt = 0; attempt < 25; attempt++) {
        pthread_mutex_lock(&g_reg.state_mu);
        bool ready = find_sink_id_by_name_locked(OINK_MIC_FEED_NAME) != 0 &&
            find_source_id_by_name_locked(OINK_MIC_INPUT_NAME) != 0;
        pthread_mutex_unlock(&g_reg.state_mu);
        if (ready) {
            return 0;
        }
        struct timespec req = { .tv_sec = 0, .tv_nsec = 20000000L };
        nanosleep(&req, NULL);
    }
    return 0;
}

void oink_linux_audio_virtual_mic_demand(
    bool *active_out,
    uint64_t *epoch_out,
    bool *feed_ready_out,
    bool *input_ready_out
) {
    pthread_mutex_lock(&g_reg.state_mu);
    bool feed_ready = find_sink_id_by_name_locked(OINK_MIC_FEED_NAME) != 0;
    bool input_ready = find_source_id_by_name_locked(OINK_MIC_INPUT_NAME) != 0;
    pthread_mutex_unlock(&g_reg.state_mu);

    if (active_out) {
        *active_out = atomic_load(&g_reg.demand_active);
    }
    if (epoch_out) {
        *epoch_out = atomic_load(&g_reg.demand_epoch);
    }
    if (feed_ready_out) {
        *feed_ready_out = feed_ready;
    }
    if (input_ready_out) {
        *input_ready_out = input_ready;
    }
}

/* ============================================================================
 * Native PipeWire Output Playback Stream (RT Process Callback)
 * ============================================================================ */

typedef void (*OinkPlaybackRenderFn)(
    void *ctx,
    float *samples,
    size_t len_floats,
    uint32_t sample_rate,
    uint32_t channels,
    uint32_t frames,
    uint64_t delay_ns,
    uint32_t padding_frames,
    uint32_t buffer_frames
);

typedef void (*OinkPlaybackErrorFn)(void *ctx, const char *message, bool invalidated);

typedef struct OinkPlaybackInfo {
    uint32_t sample_rate;
    uint32_t channels;
    uint32_t buffer_frames;
    uint32_t requested_frames;
} OinkPlaybackInfo;

typedef struct OinkPlayback {
    struct pw_thread_loop *loop;
    struct pw_stream *stream;
    struct spa_hook listener;

    pthread_mutex_t mu;
    pthread_cond_t cv;
    bool ready;
    bool stopped;
    bool failed;
    bool invalidated;
    char error[256];
    char target_name[256];

    OinkPlaybackRenderFn render_fn;
    OinkPlaybackErrorFn error_fn;
    void *rust_ctx;

    atomic_uint_fast32_t sample_rate;
    atomic_uint_fast32_t channels;
    uint32_t requested_frames;
    atomic_uint_fast32_t observed_buffer_frames;
    atomic_uint_fast64_t devices_gen_at_start;
    bool error_reported;
} OinkPlayback;

static void playback_fail(OinkPlayback *pb, const char *msg, bool invalidated) {
    bool notify = false;
    OinkPlaybackErrorFn err_fn = NULL;
    void *ctx = NULL;
    char copy[256];

    pthread_mutex_lock(&pb->mu);
    if (!pb->failed) {
        pb->failed = true;
        pb->invalidated = invalidated;
        snprintf(pb->error, sizeof(pb->error), "%s", msg ? msg : "PipeWire playback stopped");
        pthread_cond_broadcast(&pb->cv);
    }
    if (pb->ready && !pb->stopped && !pb->error_reported && pb->error_fn) {
        pb->error_reported = true;
        notify = true;
        err_fn = pb->error_fn;
        ctx = pb->rust_ctx;
        snprintf(copy, sizeof(copy), "%s", pb->error);
    }
    pthread_mutex_unlock(&pb->mu);

    if (notify) {
        err_fn(ctx, copy, invalidated);
    }
}

static bool sink_exists_now(const char *sink_name) {
    if (!sink_name || !sink_name[0]) {
        return true;
    }
    pthread_mutex_lock(&g_reg.state_mu);
    bool found = false;
    for (size_t i = 0; i < OINK_MAX_SINKS; i++) {
        if (g_reg.sinks[i].used && strcmp(g_reg.sinks[i].name, sink_name) == 0) {
            found = true;
            break;
        }
    }
    pthread_mutex_unlock(&g_reg.state_mu);
    return found;
}

static void on_playback_state_changed(
    void *data,
    enum pw_stream_state old,
    enum pw_stream_state state,
    const char *error
) {
    OinkPlayback *pb = (OinkPlayback *)data;
    if (state == PW_STREAM_STATE_STREAMING) {
        pthread_mutex_lock(&pb->mu);
        if (atomic_load_explicit(&pb->sample_rate, memory_order_relaxed) == 0) {
            atomic_store_explicit(&pb->sample_rate, OINK_DEFAULT_RATE, memory_order_relaxed);
        }
        if (atomic_load_explicit(&pb->channels, memory_order_relaxed) == 0) {
            atomic_store_explicit(&pb->channels, OINK_DEFAULT_CHANNELS, memory_order_relaxed);
        }
        pb->ready = true;
        pthread_cond_broadcast(&pb->cv);
        pthread_mutex_unlock(&pb->mu);
        return;
    }
    if (state == PW_STREAM_STATE_ERROR) {
        playback_fail(pb, error ? error : "PipeWire playback error", true);
        return;
    }
    if (old == PW_STREAM_STATE_STREAMING && state == PW_STREAM_STATE_UNCONNECTED) {
        playback_fail(pb, "PipeWire playback target disconnected", true);
    } else if (old == PW_STREAM_STATE_STREAMING && state == PW_STREAM_STATE_PAUSED) {
        if (pb->target_name[0] && !sink_exists_now(pb->target_name)) {
            playback_fail(pb, "PipeWire playback target removed", true);
        }
    }
}

static void on_playback_param_changed(void *data, uint32_t id, const struct spa_pod *param) {
    OinkPlayback *pb = (OinkPlayback *)data;
    if (!param || id != SPA_PARAM_Format) {
        return;
    }
    struct spa_audio_info_raw info;
    if (spa_format_audio_raw_parse(param, &info) >= 0) {
        if (info.rate > 0) {
            atomic_store_explicit(&pb->sample_rate, info.rate, memory_order_release);
        }
        if (info.channels > 0) {
            atomic_store_explicit(&pb->channels, info.channels, memory_order_release);
        }
    }
}

static void on_playback_process(void *data) {
    OinkPlayback *pb = (OinkPlayback *)data;
    struct pw_buffer *b = pw_stream_dequeue_buffer(pb->stream);
    if (!b) {
        return;
    }
    struct spa_data *d = &b->buffer->datas[0];
    uint32_t channels = atomic_load_explicit(&pb->channels, memory_order_acquire);
    if (channels == 0) {
        channels = OINK_DEFAULT_CHANNELS;
    }
    uint32_t sample_rate = atomic_load_explicit(&pb->sample_rate, memory_order_acquire);
    if (sample_rate == 0) {
        sample_rate = OINK_DEFAULT_RATE;
    }
    uint32_t stride = (uint32_t)sizeof(float) * channels;
    if (!d->data || stride == 0 || d->maxsize < stride) {
        pw_stream_queue_buffer(pb->stream, b);
        return;
    }
    uint32_t max_frames = d->maxsize / stride;
    uint32_t req_frames = b->requested > 0 ? (uint32_t)b->requested
        : (pb->requested_frames > 0 ? pb->requested_frames : 256u);
    uint32_t n_frames = req_frames <= max_frames ? req_frames : max_frames;
    if (n_frames == 0) {
        pw_stream_queue_buffer(pb->stream, b);
        return;
    }

    atomic_store_explicit(&pb->observed_buffer_frames, n_frames, memory_order_relaxed);

    struct pw_time pwt;
    memset(&pwt, 0, sizeof(pwt));
    uint64_t delay_ns = 0;
    uint32_t padding_frames = 0;
    if (pw_stream_get_time_n(pb->stream, &pwt, sizeof(pwt)) == 0 && pwt.rate.denom > 0) {
        uint64_t pw_now = pw_stream_get_nsec(pb->stream);
        uint64_t diff_ns = timespec_diff_ns(pw_now, pwt.now);
        uint64_t buffered_ns = (pwt.buffered * OINK_NS_PER_SEC) / sample_rate;
        uint64_t queued_ns = (pwt.queued * OINK_NS_PER_SEC) / sample_rate;
        int64_t graph_ns = 0;
        if (pwt.delay > 0) {
            int64_t base_ns = (pwt.delay * (int64_t)pwt.rate.num * (int64_t)OINK_NS_PER_SEC) / (int64_t)pwt.rate.denom;
            graph_ns = base_ns > (int64_t)diff_ns ? (base_ns - (int64_t)diff_ns) : 0;
        }
        uint64_t total_ns = buffered_ns + queued_ns + (uint64_t)graph_ns;
        delay_ns = total_ns;
        uint64_t pad = pwt.buffered + pwt.queued;
        padding_frames = pad > UINT32_MAX ? UINT32_MAX : (uint32_t)pad;
    }

    float *samples = (float *)d->data;
    size_t len_floats = (size_t)n_frames * (size_t)channels;
    pb->render_fn(
        pb->rust_ctx,
        samples,
        len_floats,
        sample_rate,
        channels,
        n_frames,
        delay_ns,
        padding_frames,
        max_frames
    );

    b->size = n_frames;
    d->chunk->offset = 0;
    d->chunk->stride = (int32_t)stride;
    d->chunk->size = n_frames * stride;
    pw_stream_queue_buffer(pb->stream, b);
}

static const struct pw_stream_events g_playback_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_playback_state_changed,
    .param_changed = on_playback_param_changed,
    .process = on_playback_process,
};

OinkPlayback *oink_linux_audio_playback_start(
    const char *sink_name,
    int64_t requested_buffer_frames,
    OinkPlaybackRenderFn render_fn,
    OinkPlaybackErrorFn error_fn,
    void *rust_ctx,
    OinkPlaybackInfo *info_out,
    char *error,
    size_t error_cap
) {
    if (!render_fn || !error_fn || !info_out) {
        write_error(error, error_cap, "invalid playback start arguments");
        return NULL;
    }
    if (oink_linux_audio_ensure_registry(error, error_cap) != 0) {
        return NULL;
    }
    if (sink_name && sink_name[0] && !sink_exists_now(sink_name)) {
        write_error(error, error_cap, "PipeWire output sink not found: %s", sink_name);
        return NULL;
    }

    OinkPlayback *pb = calloc(1, sizeof(*pb));
    if (!pb) {
        write_error(error, error_cap, "allocate playback state failed");
        return NULL;
    }
    pthread_mutex_init(&pb->mu, NULL);
    pthread_cond_init(&pb->cv, NULL);
    pb->render_fn = render_fn;
    pb->error_fn = error_fn;
    pb->rust_ctx = rust_ctx;
    atomic_init(&pb->sample_rate, OINK_DEFAULT_RATE);
    atomic_init(&pb->channels, OINK_DEFAULT_CHANNELS);
    if (requested_buffer_frames == 0) {
        pb->requested_frames = 64;
    } else if (requested_buffer_frames > 0) {
        pb->requested_frames = (uint32_t)requested_buffer_frames;
    }
    if (sink_name && sink_name[0]) {
        snprintf(pb->target_name, sizeof(pb->target_name), "%s", sink_name);
    }
    atomic_store(&pb->devices_gen_at_start, oink_linux_audio_devices_generation());

    pb->loop = pw_thread_loop_new("oink-pw-playback", NULL);
    if (!pb->loop) {
        write_error(error, error_cap, "create PipeWire playback loop failed");
        goto fail;
    }

    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Playback",
        PW_KEY_MEDIA_ROLE, "Music",
        PW_KEY_APP_NAME, "Oink",
        PW_KEY_NODE_NAME, "oink-playback",
        PW_KEY_NODE_DESCRIPTION, "Oink Audio Playback",
        NULL
    );
    if (!props) {
        write_error(error, error_cap, "allocate PipeWire playback properties failed");
        goto fail;
    }
    if (pb->target_name[0]) {
        pw_properties_set(props, PW_KEY_TARGET_OBJECT, pb->target_name);
    }
    if (pb->requested_frames > 0) {
        pw_properties_setf(props, PW_KEY_NODE_LATENCY, "%u/%u", pb->requested_frames, OINK_DEFAULT_RATE);
    }

    pb->stream = pw_stream_new_simple(
        pw_thread_loop_get_loop(pb->loop),
        "oink-playback",
        props,
        &g_playback_events,
        pb
    );
    if (!pb->stream) {
        write_error(error, error_cap, "create PipeWire playback stream failed");
        goto fail;
    }

    uint8_t pod_buf[512];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    const struct spa_pod *params[1];
    struct spa_audio_info_raw fmt = SPA_AUDIO_INFO_RAW_INIT(
        .format = SPA_AUDIO_FORMAT_F32,
        .rate = OINK_DEFAULT_RATE,
        .channels = OINK_DEFAULT_CHANNELS,
        .position = { SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR }
    );
    params[0] = spa_format_audio_raw_build(&b, SPA_PARAM_EnumFormat, &fmt);

    enum pw_stream_flags flags =
        PW_STREAM_FLAG_AUTOCONNECT |
        PW_STREAM_FLAG_MAP_BUFFERS |
        PW_STREAM_FLAG_RT_PROCESS |
        PW_STREAM_FLAG_DONT_RECONNECT;
    if (pw_stream_connect(pb->stream, PW_DIRECTION_OUTPUT, PW_ID_ANY, flags, params, 1) < 0) {
        write_error(error, error_cap, "connect PipeWire playback stream failed");
        goto fail;
    }
    if (pw_thread_loop_start(pb->loop) < 0) {
        write_error(error, error_cap, "start PipeWire playback loop failed");
        goto fail;
    }

    struct timespec deadline;
    add_ms_to_realtime_timespec(&deadline, 2000);
    pthread_mutex_lock(&pb->mu);
    while (!pb->ready && !pb->failed) {
        if (pthread_cond_timedwait(&pb->cv, &pb->mu, &deadline) == ETIMEDOUT) {
            snprintf(pb->error, sizeof(pb->error), "PipeWire playback stream timed out waiting to start");
            pb->failed = true;
            break;
        }
    }
    if (pb->failed) {
        write_error(error, error_cap, "%s", pb->error[0] ? pb->error : "PipeWire playback failed");
        pthread_mutex_unlock(&pb->mu);
        goto fail;
    }
    uint32_t obs = atomic_load(&pb->observed_buffer_frames);
    info_out->sample_rate = atomic_load(&pb->sample_rate);
    info_out->channels = atomic_load(&pb->channels);
    info_out->requested_frames = pb->requested_frames;
    info_out->buffer_frames = obs ? obs : (pb->requested_frames ? pb->requested_frames : 256u);
    pthread_mutex_unlock(&pb->mu);
    return pb;

fail:
    if (pb->loop) {
        pw_thread_loop_stop(pb->loop);
    }
    if (pb->stream) {
        pw_stream_destroy(pb->stream);
    }
    if (pb->loop) {
        pw_thread_loop_destroy(pb->loop);
    }
    pthread_cond_destroy(&pb->cv);
    pthread_mutex_destroy(&pb->mu);
    free(pb);
    return NULL;
}

bool oink_linux_audio_playback_check_invalidated(OinkPlayback *pb) {
    if (!pb) {
        return false;
    }
    if (pb->invalidated) {
        return true;
    }
    if (pb->target_name[0] &&
        atomic_load(&pb->devices_gen_at_start) != oink_linux_audio_devices_generation() &&
        !sink_exists_now(pb->target_name)) {
        playback_fail(pb, "PipeWire playback sink removed", true);
        return true;
    }
    return false;
}

void oink_linux_audio_playback_stop(OinkPlayback *pb) {
    if (!pb) {
        return;
    }
    pthread_mutex_lock(&pb->mu);
    pb->stopped = true;
    pthread_mutex_unlock(&pb->mu);

    if (pb->loop) {
        pw_thread_loop_stop(pb->loop);
    }
    if (pb->stream) {
        pw_stream_destroy(pb->stream);
        pb->stream = NULL;
    }
    if (pb->loop) {
        pw_thread_loop_destroy(pb->loop);
        pb->loop = NULL;
    }
    pthread_cond_destroy(&pb->cv);
    pthread_mutex_destroy(&pb->mu);
    free(pb);
}

/* ============================================================================
 * Native PipeWire System Sink Monitor Capture (loop-serialized w/ idle tick)
 * ============================================================================ */

typedef void (*OinkCaptureSamplesFn)(
    void *ctx,
    const float *samples,
    size_t len_floats,
    uint64_t delay_ns,
    bool discontinuity
);
typedef void (*OinkCaptureTickFn)(void *ctx);
typedef void (*OinkCaptureErrorFn)(void *ctx, const char *message, const char *restart_reason);

typedef struct OinkCapture {
    struct pw_thread_loop *loop;
    struct pw_stream *stream;
    struct spa_source *tick_timer;

    pthread_mutex_t mu;
    pthread_mutex_t callback_mu;
    pthread_cond_t cv;
    bool ready;
    bool stopped;
    bool failed;
    bool invalidated;
    bool capture_sink;
    char error[256];
    char target_name[256];

    OinkCaptureSamplesFn samples_fn;
    OinkCaptureTickFn tick_fn;
    OinkCaptureErrorFn error_fn;
    void *rust_ctx;

    uint32_t requested_rate;
    atomic_uint_fast32_t sample_rate;
    atomic_uint_fast32_t channels;
    atomic_uint_fast64_t last_process_ns;
    atomic_uint_fast64_t devices_gen_at_start;
    bool error_reported;
} OinkCapture;

static uint64_t monotonic_now_ns(void) {
    struct timespec ts;
    clock_gettime(CLOCK_MONOTONIC, &ts);
    return (uint64_t)ts.tv_sec * OINK_NS_PER_SEC + (uint64_t)ts.tv_nsec;
}

static bool capture_target_exists_now(const OinkCapture *cap) {
    if (!cap->target_name[0]) {
        return true;
    }
    pthread_mutex_lock(&g_reg.state_mu);
    bool found = cap->capture_sink
        ? (find_sink_id_by_name_locked(cap->target_name) != 0)
        : (find_source_id_by_name_locked(cap->target_name) != 0);
    pthread_mutex_unlock(&g_reg.state_mu);
    return found;
}

static void capture_fail(OinkCapture *cap, const char *msg, const char *restart_reason, bool invalidated) {
    bool notify = false;
    OinkCaptureErrorFn err_fn = NULL;
    void *ctx = NULL;
    char copy[256];

    pthread_mutex_lock(&cap->mu);
    if (!cap->failed) {
        cap->failed = true;
        if (invalidated) {
            cap->invalidated = true;
        }
        snprintf(cap->error, sizeof(cap->error), "%s", msg ? msg : "PipeWire capture stopped");
        pthread_cond_broadcast(&cap->cv);
    }
    if (cap->ready && !cap->stopped && !cap->error_reported && cap->error_fn) {
        cap->error_reported = true;
        notify = true;
        err_fn = cap->error_fn;
        ctx = cap->rust_ctx;
        snprintf(copy, sizeof(copy), "%s", cap->error);
    }
    pthread_mutex_unlock(&cap->mu);

    if (notify) {
        err_fn(ctx, copy, restart_reason);
    }
}

static void on_capture_state_changed(
    void *data,
    enum pw_stream_state old,
    enum pw_stream_state state,
    const char *error
) {
    OinkCapture *cap = (OinkCapture *)data;
    if (state == PW_STREAM_STATE_STREAMING) {
        pthread_mutex_lock(&cap->mu);
        cap->ready = true;
        pthread_cond_broadcast(&cap->cv);
        pthread_mutex_unlock(&cap->mu);
        return;
    }
    if (state == PW_STREAM_STATE_ERROR) {
        capture_fail(cap, error ? error : "PipeWire capture stream error", NULL, true);
        return;
    }
    if (old == PW_STREAM_STATE_STREAMING && state == PW_STREAM_STATE_UNCONNECTED) {
        capture_fail(
            cap,
            cap->capture_sink ? "default PipeWire sink disconnected" : "PipeWire microphone disconnected",
            cap->capture_sink ? "audio output disconnected" : NULL,
            true
        );
    } else if (old == PW_STREAM_STATE_STREAMING && state == PW_STREAM_STATE_PAUSED) {
        if (cap->target_name[0] && !capture_target_exists_now(cap)) {
            capture_fail(
                cap,
                cap->capture_sink ? "PipeWire sink removed" : "PipeWire microphone removed",
                cap->capture_sink ? "audio output disconnected" : NULL,
                true
            );
        }
    }
}

static void on_capture_param_changed(void *data, uint32_t id, const struct spa_pod *param) {
    OinkCapture *cap = (OinkCapture *)data;
    if (!param || id != SPA_PARAM_Format) {
        return;
    }
    struct spa_audio_info_raw info;
    if (spa_format_audio_raw_parse(param, &info) >= 0) {
        if (info.rate > 0) {
            atomic_store_explicit(&cap->sample_rate, info.rate, memory_order_release);
        }
        if (info.channels > 0) {
            atomic_store_explicit(&cap->channels, info.channels, memory_order_release);
        }
    }
}

static void on_capture_process(void *data) {
    OinkCapture *cap = (OinkCapture *)data;
    struct pw_buffer *b = pw_stream_dequeue_buffer(cap->stream);
    if (!b) {
        return;
    }
    struct spa_data *d = &b->buffer->datas[0];
    uint32_t channels = atomic_load_explicit(&cap->channels, memory_order_acquire);
    if (channels == 0) {
        channels = OINK_DEFAULT_CHANNELS;
    }
    uint32_t sample_rate = atomic_load_explicit(&cap->sample_rate, memory_order_acquire);
    if (sample_rate == 0) {
        sample_rate = cap->requested_rate;
    }
    (void)sample_rate;
    atomic_store_explicit(&cap->last_process_ns, monotonic_now_ns(), memory_order_relaxed);
    if (d->data && d->chunk && d->chunk->size > 0 && d->maxsize > 0) {
        uint32_t offset = d->chunk->offset % d->maxsize;
        uint32_t avail = d->maxsize - offset;
        uint32_t bytes = d->chunk->size < avail ? d->chunk->size : avail;
        uint32_t frame_bytes = (uint32_t)sizeof(float) * channels;
        uint32_t aligned = (bytes / frame_bytes) * frame_bytes;
        if (aligned > 0) {
            uint64_t delay_ns = 0;
            struct pw_time pwt;
            memset(&pwt, 0, sizeof(pwt));
            if (pw_stream_get_time_n(cap->stream, &pwt, sizeof(pwt)) == 0 &&
                pwt.rate.denom > 0 && pwt.delay > 0) {
                uint64_t pw_now = pw_stream_get_nsec(cap->stream);
                uint64_t diff_ns = timespec_diff_ns(pw_now, pwt.now);
                int64_t raw_ns = (pwt.delay * (int64_t)pwt.rate.num * (int64_t)OINK_NS_PER_SEC) /
                    (int64_t)pwt.rate.denom;
                if (raw_ns > (int64_t)diff_ns) {
                    delay_ns = (uint64_t)(raw_ns - (int64_t)diff_ns);
                }
            }
            bool discontinuity = (d->chunk->flags & SPA_CHUNK_FLAG_CORRUPTED) != 0;
            const float *samples = (const float *)((const uint8_t *)d->data + offset);
            pthread_mutex_lock(&cap->callback_mu);
            cap->samples_fn(cap->rust_ctx, samples, aligned / sizeof(float), delay_ns, discontinuity);
            pthread_mutex_unlock(&cap->callback_mu);
        }
    }
    pw_stream_queue_buffer(cap->stream, b);
}

static void on_capture_timer(void *data, uint64_t expirations) {
    (void)expirations;
    OinkCapture *cap = (OinkCapture *)data;
    if (!cap->tick_fn) {
        return;
    }
    uint64_t last = atomic_load_explicit(&cap->last_process_ns, memory_order_relaxed);
    uint64_t now = monotonic_now_ns();
    if (last != 0 && now >= last && (now - last) < 50000000ULL) {
        return;
    }
    if (pthread_mutex_trylock(&cap->callback_mu) == 0) {
        cap->tick_fn(cap->rust_ctx);
        pthread_mutex_unlock(&cap->callback_mu);
    }
}

static const struct pw_stream_events g_capture_events = {
    PW_VERSION_STREAM_EVENTS,
    .state_changed = on_capture_state_changed,
    .param_changed = on_capture_param_changed,
    .process = on_capture_process,
};

OinkCapture *oink_linux_audio_capture_start_ex(
    const char *target_name,
    bool capture_sink,
    uint32_t sample_rate,
    uint32_t requested_frames,
    OinkCaptureSamplesFn samples_fn,
    OinkCaptureTickFn tick_fn,
    OinkCaptureErrorFn error_fn,
    void *rust_ctx,
    char *error,
    size_t error_cap
) {
    if (!samples_fn || !tick_fn || !error_fn) {
        write_error(error, error_cap, "invalid capture start arguments");
        return NULL;
    }
    if (oink_linux_audio_ensure_registry(error, error_cap) != 0) {
        return NULL;
    }

    OinkCapture *cap = calloc(1, sizeof(*cap));
    if (!cap) {
        write_error(error, error_cap, "allocate capture state failed");
        return NULL;
    }
    pthread_mutex_init(&cap->mu, NULL);
    pthread_mutex_init(&cap->callback_mu, NULL);
    pthread_cond_init(&cap->cv, NULL);
    cap->samples_fn = samples_fn;
    cap->tick_fn = tick_fn;
    cap->error_fn = error_fn;
    cap->rust_ctx = rust_ctx;
    cap->capture_sink = capture_sink;
    cap->requested_rate = sample_rate ? sample_rate : OINK_DEFAULT_RATE;
    atomic_init(&cap->sample_rate, cap->requested_rate);
    atomic_init(&cap->channels, OINK_DEFAULT_CHANNELS);
    atomic_init(&cap->last_process_ns, 0);
    if (target_name && target_name[0]) {
        snprintf(cap->target_name, sizeof(cap->target_name), "%s", target_name);
    }
    atomic_store(&cap->devices_gen_at_start, oink_linux_audio_devices_generation());
    if (cap->target_name[0] && !capture_target_exists_now(cap)) {
        write_error(error, error_cap, "PipeWire capture target unavailable: %s", cap->target_name);
        pthread_cond_destroy(&cap->cv);
        pthread_mutex_destroy(&cap->callback_mu);
        pthread_mutex_destroy(&cap->mu);
        free(cap);
        return NULL;
    }

    cap->loop = pw_thread_loop_new(capture_sink ? "oink-pw-capture" : "oink-pw-mic", NULL);
    if (!cap->loop) {
        write_error(error, error_cap, "create PipeWire capture loop failed");
        goto fail;
    }

    struct pw_properties *props = pw_properties_new(
        PW_KEY_MEDIA_TYPE, "Audio",
        PW_KEY_MEDIA_CATEGORY, "Capture",
        PW_KEY_MEDIA_ROLE, capture_sink ? "Music" : "Communication",
        PW_KEY_APP_NAME, "Oink",
        PW_KEY_NODE_NAME, capture_sink ? "oink-capture" : "oink-mic-capture",
        PW_KEY_NODE_DESCRIPTION, capture_sink ? "Oink System Audio Capture" : "Oink Microphone Capture",
        NULL
    );
    if (!props) {
        write_error(error, error_cap, "allocate PipeWire capture properties failed");
        goto fail;
    }
    if (capture_sink) {
        pw_properties_set(props, PW_KEY_STREAM_CAPTURE_SINK, "true");
    }
    if (cap->target_name[0]) {
        pw_properties_set(props, PW_KEY_TARGET_OBJECT, cap->target_name);
    }
    if (requested_frames > 0) {
        pw_properties_setf(props, PW_KEY_NODE_LATENCY, "%u/%u", requested_frames, cap->requested_rate);
    }

    struct pw_loop *pw_loop = pw_thread_loop_get_loop(cap->loop);
    cap->stream = pw_stream_new_simple(
        pw_loop,
        capture_sink ? "oink-capture" : "oink-mic-capture",
        props,
        &g_capture_events,
        cap
    );
    if (!cap->stream) {
        write_error(error, error_cap, "create PipeWire capture stream failed");
        goto fail;
    }

    cap->tick_timer = pw_loop_add_timer(pw_loop, on_capture_timer, cap);
    if (cap->tick_timer) {
        struct timespec first = { .tv_sec = 0, .tv_nsec = 20000000L };
        struct timespec interval = { .tv_sec = 0, .tv_nsec = 20000000L };
        pw_loop_update_timer(pw_loop, cap->tick_timer, &first, &interval, false);
    }

    uint8_t pod_buf[512];
    struct spa_pod_builder b = SPA_POD_BUILDER_INIT(pod_buf, sizeof(pod_buf));
    const struct spa_pod *params[1];
    struct spa_audio_info_raw fmt = SPA_AUDIO_INFO_RAW_INIT(
        .format = SPA_AUDIO_FORMAT_F32,
        .rate = cap->requested_rate,
        .channels = OINK_DEFAULT_CHANNELS,
        .position = { SPA_AUDIO_CHANNEL_FL, SPA_AUDIO_CHANNEL_FR }
    );
    params[0] = spa_format_audio_raw_build(&b, SPA_PARAM_EnumFormat, &fmt);

    enum pw_stream_flags flags =
        PW_STREAM_FLAG_AUTOCONNECT |
        PW_STREAM_FLAG_MAP_BUFFERS |
        PW_STREAM_FLAG_RT_PROCESS |
        PW_STREAM_FLAG_DONT_RECONNECT;
    if (pw_stream_connect(cap->stream, PW_DIRECTION_INPUT, PW_ID_ANY, flags, params, 1) < 0) {
        write_error(error, error_cap, "connect PipeWire capture stream failed");
        goto fail;
    }
    if (pw_thread_loop_start(cap->loop) < 0) {
        write_error(error, error_cap, "start PipeWire capture loop failed");
        goto fail;
    }

    struct timespec deadline;
    add_ms_to_realtime_timespec(&deadline, 2000);
    pthread_mutex_lock(&cap->mu);
    while (!cap->ready && !cap->failed) {
        if (pthread_cond_timedwait(&cap->cv, &cap->mu, &deadline) == ETIMEDOUT) {
            snprintf(cap->error, sizeof(cap->error), "PipeWire capture stream timed out waiting to start");
            cap->failed = true;
            break;
        }
    }
    if (cap->failed) {
        write_error(error, error_cap, "%s", cap->error[0] ? cap->error : "PipeWire capture failed");
        pthread_mutex_unlock(&cap->mu);
        goto fail;
    }
    pthread_mutex_unlock(&cap->mu);
    return cap;

fail:
    if (cap->loop) {
        pw_thread_loop_stop(cap->loop);
    }
    if (cap->tick_timer && cap->loop) {
        pw_loop_destroy_source(pw_thread_loop_get_loop(cap->loop), cap->tick_timer);
        cap->tick_timer = NULL;
    }
    if (cap->stream) {
        pw_stream_destroy(cap->stream);
    }
    if (cap->loop) {
        pw_thread_loop_destroy(cap->loop);
    }
    pthread_cond_destroy(&cap->cv);
    pthread_mutex_destroy(&cap->callback_mu);
    pthread_mutex_destroy(&cap->mu);
    free(cap);
    return NULL;
}

OinkCapture *oink_linux_audio_capture_start(
    const char *target_sink,
    uint32_t sample_rate,
    OinkCaptureSamplesFn samples_fn,
    OinkCaptureTickFn tick_fn,
    OinkCaptureErrorFn error_fn,
    void *rust_ctx,
    char *error,
    size_t error_cap
) {
    return oink_linux_audio_capture_start_ex(
        target_sink,
        true,
        sample_rate,
        0,
        samples_fn,
        tick_fn,
        error_fn,
        rust_ctx,
        error,
        error_cap
    );
}

bool oink_linux_audio_capture_check_invalidated(OinkCapture *cap) {
    if (!cap) {
        return false;
    }
    pthread_mutex_lock(&cap->mu);
    bool inv = cap->invalidated;
    pthread_mutex_unlock(&cap->mu);
    if (inv) {
        return true;
    }
    if (cap->target_name[0] &&
        atomic_load(&cap->devices_gen_at_start) != oink_linux_audio_devices_generation() &&
        !capture_target_exists_now(cap)) {
        capture_fail(
            cap,
            cap->capture_sink ? "PipeWire sink removed" : "PipeWire microphone removed",
            cap->capture_sink ? "audio output disconnected" : NULL,
            true
        );
        return true;
    }
    return false;
}

void oink_linux_audio_capture_stop(OinkCapture *cap) {
    if (!cap) {
        return;
    }
    pthread_mutex_lock(&cap->mu);
    cap->stopped = true;
    pthread_mutex_unlock(&cap->mu);

    if (cap->loop) {
        pw_thread_loop_stop(cap->loop);
    }
    if (cap->tick_timer && cap->loop) {
        pw_loop_destroy_source(pw_thread_loop_get_loop(cap->loop), cap->tick_timer);
        cap->tick_timer = NULL;
    }
    if (cap->stream) {
        pw_stream_destroy(cap->stream);
        cap->stream = NULL;
    }
    if (cap->loop) {
        pw_thread_loop_destroy(cap->loop);
        cap->loop = NULL;
    }
    pthread_cond_destroy(&cap->cv);
    pthread_mutex_destroy(&cap->callback_mu);
    pthread_mutex_destroy(&cap->mu);
    free(cap);
}
