/*
 * FerrumOS bounded libpulse client wire implementation.
 *
 * This is a from-scratch PulseAudio native-protocol client used by the
 * in-tree libpulse.so.0 / libpulse-simple.so.0 subset.  It speaks the same
 * v20 tagstruct/pstream protocol as the FerrumOS server (and real
 * PulseAudio servers) over AF_UNIX.  It deliberately has no dependency on
 * the host libpulse.
 */
#ifndef FERRUM_PULSE_WIRE_H
#define FERRUM_PULSE_WIRE_H

#include <stddef.h>
#include <stdint.h>

#define FP_INVALID_INDEX 0xffffffffu
#define FP_PROTOCOL_VERSION 35u
#define FP_COOKIE_LEN 256
#define FP_MAX_PACKET (1u << 20)
#define FP_MAX_REQUESTS 64

/* PA_ERR_* */
#define FP_OK 0
#define FP_ERR_ACCESS 1
#define FP_ERR_COMMAND 2
#define FP_ERR_INVALID 3
#define FP_ERR_NOENTITY 5
#define FP_ERR_CONNECTIONREFUSED 6
#define FP_ERR_PROTOCOL 7
#define FP_ERR_CONNECTIONTERMINATED 11
#define FP_ERR_INVALIDSERVER 13
#define FP_ERR_VERSION 17
#define FP_ERR_NOTSUPPORTED 19
#define FP_ERR_IO 25

/* PA_SAMPLE_* */
#define FP_SAMPLE_U8 0
#define FP_SAMPLE_S16LE 3
#define FP_SAMPLE_FLOAT32LE 5
#define FP_SAMPLE_S32LE 7

struct fp_buf {
    uint8_t *p;
    size_t len;
    size_t cap;
};

struct fp_attr {
    uint32_t maxlength;
    uint32_t tlength;
    uint32_t prebuf;
    uint32_t minreq;
};

struct fp_conn {
    int fd;
    uint32_t next_tag;
    uint32_t version;
    int error;
    char errmsg[256];
    uint32_t req_stream[FP_MAX_REQUESTS];
    uint32_t req_bytes[FP_MAX_REQUESTS];
    int req_n;
};

void fp_buf_init(struct fp_buf *b);
void fp_buf_free(struct fp_buf *b);
void fp_buf_u8(struct fp_buf *b, uint8_t v);
void fp_buf_u32(struct fp_buf *b, uint32_t v);
void fp_buf_u64(struct fp_buf *b, uint64_t v);
void fp_buf_str(struct fp_buf *b, const char *s);
void fp_buf_null(struct fp_buf *b);
void fp_buf_ss(struct fp_buf *b, uint8_t format, uint8_t channels, uint32_t rate);
void fp_buf_cmap(struct fp_buf *b, uint8_t channels, const uint8_t *map);
void fp_buf_cvol(struct fp_buf *b, uint8_t channels, const uint32_t *values);
void fp_buf_bool(struct fp_buf *b, int v);
void fp_buf_timeval(struct fp_buf *b, uint32_t sec, uint32_t usec);
void fp_buf_arbitrary(struct fp_buf *b, const void *data, size_t len);
void fp_buf_proplist_start(struct fp_buf *b);
void fp_buf_proplist_kv(struct fp_buf *b, const char *k, const char *v);
void fp_buf_proplist_end(struct fp_buf *b);
void fp_buf_begin(struct fp_buf *b, uint32_t cmd, uint32_t tag);
int fp_send(struct fp_conn *c, const struct fp_buf *b);

struct fp_rd {
    const uint8_t *p;
    size_t len;
    size_t pos;
};
void fp_rd_init(struct fp_rd *r, const uint8_t *p, size_t len);
int fp_rd_u8(struct fp_rd *r, uint8_t *v);
int fp_rd_u32(struct fp_rd *r, uint32_t *v);
int fp_rd_u64(struct fp_rd *r, uint64_t *v);
int fp_rd_str(struct fp_rd *r, const char **s); /* *s = NULL for PA_TAG_STRING_NULL */
int fp_rd_ss(struct fp_rd *r, uint8_t *fmt, uint8_t *ch, uint32_t *rate);
int fp_rd_cmap(struct fp_rd *r, uint8_t *ch, uint8_t *map, size_t mapcap);
int fp_rd_cvol(struct fp_rd *r, uint8_t *ch, uint32_t *values, size_t valcap);
int fp_rd_bool(struct fp_rd *r, int *v);
int fp_rd_usec(struct fp_rd *r, uint64_t *v);
int fp_rd_timeval(struct fp_rd *r, uint32_t *sec, uint32_t *usec);
int fp_rd_skip_proplist(struct fp_rd *r);
int fp_rd_eof(const struct fp_rd *r);

int fp_conn_open(struct fp_conn *c, const char *server, const char *app);
void fp_conn_close(struct fp_conn *c);
void fp_conn_error(struct fp_conn *c, int code, const char *what);

/* Read one packet.  Returns 1 on success, 0 on EOF, -1 on error.  A
 * non-control channel (memblock) is discarded. */
int fp_recv_packet(struct fp_conn *c, uint32_t *cmd, uint32_t *tag,
                   uint8_t **payload, size_t *plen);
void fp_packet_free(uint8_t *p);
int fp_wait_reply(struct fp_conn *c, uint32_t tag, uint8_t **payload,
                  size_t *plen);
int fp_wait_list_reply(struct fp_conn *c, uint32_t tag, uint8_t **payload,
                       size_t *plen);

/* Take pending PA_COMMAND_REQUEST credits for a stream. */
uint32_t fp_take_credits(struct fp_conn *c, uint32_t stream);
void fp_note_credits(struct fp_conn *c, uint32_t stream, uint32_t bytes);
uint32_t fp_poll_credits(struct fp_conn *c, uint32_t stream, int timeout_ms);
uint32_t fp_new_tag(struct fp_conn *c);

int fp_create_playback(struct fp_conn *c, uint8_t format, uint8_t channels,
                       uint32_t rate, const uint8_t *map,
                       const struct fp_attr *attr, uint32_t *stream,
                       uint32_t *missing, struct fp_attr *chosen);
int fp_delete_playback(struct fp_conn *c, uint32_t stream);
int fp_create_record(struct fp_conn *c, uint8_t format, uint8_t channels,
                     uint32_t rate, const uint8_t *map, const char *source,
                     uint32_t maxlength, uint32_t fragsize, uint32_t *stream,
                     uint32_t *chosen_maxlength, uint32_t *chosen_fragsize);
int fp_delete_record(struct fp_conn *c, uint32_t stream);
int fp_cork_record(struct fp_conn *c, uint32_t stream, int cork);
int fp_flush_record(struct fp_conn *c, uint32_t stream);
int fp_recv_record(struct fp_conn *c, uint32_t stream, uint8_t **data,
                   size_t *len, int timeout_ms);
int fp_set_source_volume(struct fp_conn *c, const char *source, uint32_t left,
                         uint32_t right);
int fp_set_source_mute(struct fp_conn *c, const char *source, int mute);
int fp_drain(struct fp_conn *c, uint32_t stream);
int fp_flush(struct fp_conn *c, uint32_t stream);
int fp_cork(struct fp_conn *c, uint32_t stream, int cork);
int fp_get_latency(struct fp_conn *c, uint32_t stream, uint64_t *usec,
                   int *negative);
int fp_set_sink_volume(struct fp_conn *c, const char *sink, uint32_t left,
                       uint32_t right);
int fp_set_sink_mute(struct fp_conn *c, const char *sink, int mute);
int fp_write_memblock(struct fp_conn *c, uint32_t stream, uint64_t offset,
                      const void *data, size_t len);

/* Introspection parsers.  Each callback receives the tagstruct payload and
 * returns 0 to continue. */
struct fp_server_info {
    char server_name[64];
    char server_version[64];
    char user_name[64];
    char host_name[64];
    uint8_t format;
    uint8_t channels;
    uint32_t rate;
    char default_sink[128];
    char default_source[128];
    uint32_t cookie;
};

int fp_get_server_info(struct fp_conn *c, struct fp_server_info *out);
int fp_get_sink_list(struct fp_conn *c,
                     int (*cb)(const uint8_t *payload, size_t len, void *u),
                     void *u);
int fp_get_source_list(struct fp_conn *c,
                       int (*cb)(const uint8_t *payload, size_t len, void *u),
                       void *u);
int fp_get_sink_input_list(struct fp_conn *c,
                           int (*cb)(const uint8_t *payload, size_t len,
                                     void *u),
                           void *u);

#endif
