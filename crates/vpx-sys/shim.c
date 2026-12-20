// SPDX-License-Identifier: GPL-3.0-only
// SPDX-FileCopyrightText: 2026 Ahmet OZER

/* Thin C layer over the libvpx VP8 encoder, so the Rust side needs no
 * bindings for vpx_codec_enc_cfg_t / vpx_image_t / vpx_codec_cx_pkt_t (their
 * layouts differ per libvpx version and target). */
#include <stdint.h>
#include <stdlib.h>
#include <string.h>

#include "vpx/vp8cx.h"
#include "vpx/vpx_encoder.h"

typedef struct ukvp8 {
  vpx_codec_ctx_t ctx;
  vpx_codec_enc_cfg_t cfg;
  int open;
} ukvp8;

typedef struct ukvp8_params {
  uint32_t width, height;
  uint32_t fps;
  uint32_t kbps;
  uint32_t threads;
  int32_t cpu_used;        /* -16..16; negative = fixed speed */
  uint32_t screen_content; /* VP8E_SET_SCREEN_CONTENT_MODE: 0, 1 or 2 */
  uint32_t kf_max_dist;    /* 0 = keyframes on request only */
  uint32_t drop_frame_thresh;
  uint32_t psnr;           /* compute PSNR packets (bench only) */
  uint32_t max_quantizer;  /* 0..63; 0 = libwebrtc's 56 */
} ukvp8_params;

/* One output packet. */
typedef void (*ukvp8_sink)(void *opaque, const uint8_t *data, size_t len,
                           int key);

const char *ukvp8_version(void) { return vpx_codec_version_str(); }
const char *ukvp8_build_config(void) { return vpx_codec_build_config(); }

static int token_partitions(uint32_t threads) {
  if (threads >= 8) return VP8_EIGHT_TOKENPARTITION;
  if (threads >= 4) return VP8_FOUR_TOKENPARTITION;
  if (threads >= 2) return VP8_TWO_TOKENPARTITION;
  return VP8_ONE_TOKENPARTITION;
}

/* Returns NULL on failure; *err gets a static message. */
ukvp8 *ukvp8_open(const ukvp8_params *p, const char **err) {
  ukvp8 *e = calloc(1, sizeof(*e));
  if (!e) {
    *err = "out of memory";
    return NULL;
  }
  vpx_codec_iface_t *iface = vpx_codec_vp8_cx();
  if (vpx_codec_enc_config_default(iface, &e->cfg, 0)) {
    *err = "vpx_codec_enc_config_default failed";
    free(e);
    return NULL;
  }
  vpx_codec_enc_cfg_t *c = &e->cfg;
  c->g_w = p->width;
  c->g_h = p->height;
  c->g_timebase.num = 1;
  c->g_timebase.den = 90000;
  c->g_threads = p->threads;
  c->g_lag_in_frames = 0;
  c->g_error_resilient = VPX_ERROR_RESILIENT_DEFAULT;
  c->g_pass = VPX_RC_ONE_PASS;
  c->rc_end_usage = VPX_CBR;
  c->rc_target_bitrate = p->kbps;
  c->rc_dropframe_thresh = p->drop_frame_thresh;
  c->rc_resize_allowed = 0;
  /* The values libwebrtc uses for VP8 realtime. */
  c->rc_min_quantizer = 2;
  c->rc_max_quantizer = p->max_quantizer ? p->max_quantizer : 56;
  c->rc_undershoot_pct = 100;
  c->rc_overshoot_pct = 15;
  c->rc_buf_initial_sz = 500;
  c->rc_buf_optimal_sz = 600;
  c->rc_buf_sz = 1000;
  if (p->kf_max_dist) {
    c->kf_mode = VPX_KF_AUTO;
    c->kf_min_dist = 0;
    c->kf_max_dist = p->kf_max_dist;
  } else {
    c->kf_mode = VPX_KF_DISABLED;
  }
  vpx_codec_flags_t flags = p->psnr ? VPX_CODEC_USE_PSNR : 0;
  if (vpx_codec_enc_init(&e->ctx, iface, c, flags)) {
    *err = "vpx_codec_enc_init failed";
    free(e);
    return NULL;
  }
  e->open = 1;
  vpx_codec_control(&e->ctx, VP8E_SET_CPUUSED, p->cpu_used);
  vpx_codec_control(&e->ctx, VP8E_SET_NOISE_SENSITIVITY, 0);
  vpx_codec_control(&e->ctx, VP8E_SET_STATIC_THRESHOLD, 1);
  vpx_codec_control(&e->ctx, VP8E_SET_TOKEN_PARTITIONS,
                    token_partitions(p->threads));
  /* libwebrtc: 0.5 * target buffer (600 ms) * fps / 10 -> percent of an
   * average frame a keyframe may use. */
  unsigned int intra = (unsigned int)(600 * 0.5 * p->fps / 10);
  if (intra < 300) intra = 300;
  vpx_codec_control(&e->ctx, VP8E_SET_MAX_INTRA_BITRATE_PCT, intra);
  vpx_codec_control(&e->ctx, VP8E_SET_SCREEN_CONTENT_MODE, p->screen_content);
  return e;
}

const char *ukvp8_error(ukvp8 *e) {
  const char *d = vpx_codec_error_detail(&e->ctx);
  return d ? d : vpx_codec_error(&e->ctx);
}

/* New target bitrate without a keyframe. 0 on success. */
int ukvp8_set_kbps(ukvp8 *e, uint32_t kbps) {
  e->cfg.rc_target_bitrate = kbps;
  return vpx_codec_enc_config_set(&e->ctx, &e->cfg) == VPX_CODEC_OK ? 0 : -1;
}

/* Encode one I420 picture. pts and duration are in 1/90000 s. Every frame
 * packet goes to sink; *psnr (if not NULL and enabled) gets the overall
 * PSNR, or stays unchanged. Returns 0 on success. */
int ukvp8_encode(ukvp8 *e, const uint8_t *y, int ys, const uint8_t *u, int us,
                 const uint8_t *v, int vs, int64_t pts, uint32_t duration,
                 int force_key, ukvp8_sink sink, void *opaque, double *psnr) {
  vpx_image_t img;
  if (!vpx_img_wrap(&img, VPX_IMG_FMT_I420, e->cfg.g_w, e->cfg.g_h, 1,
                    (unsigned char *)y))
    return -1;
  img.planes[VPX_PLANE_Y] = (unsigned char *)y;
  img.planes[VPX_PLANE_U] = (unsigned char *)u;
  img.planes[VPX_PLANE_V] = (unsigned char *)v;
  img.stride[VPX_PLANE_Y] = ys;
  img.stride[VPX_PLANE_U] = us;
  img.stride[VPX_PLANE_V] = vs;
  vpx_enc_frame_flags_t fl = force_key ? VPX_EFLAG_FORCE_KF : 0;
  if (vpx_codec_encode(&e->ctx, &img, pts, duration, fl, VPX_DL_REALTIME))
    return -1;
  vpx_codec_iter_t it = NULL;
  const vpx_codec_cx_pkt_t *pkt;
  while ((pkt = vpx_codec_get_cx_data(&e->ctx, &it))) {
    if (pkt->kind == VPX_CODEC_CX_FRAME_PKT) {
      sink(opaque, pkt->data.frame.buf, pkt->data.frame.sz,
           (pkt->data.frame.flags & VPX_FRAME_IS_KEY) != 0);
    } else if (pkt->kind == VPX_CODEC_PSNR_PKT && psnr) {
      *psnr = pkt->data.psnr.psnr[0];
    }
  }
  return 0;
}

void ukvp8_close(ukvp8 *e) {
  if (!e) return;
  if (e->open) vpx_codec_destroy(&e->ctx);
  free(e);
}
