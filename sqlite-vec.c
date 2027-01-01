#include "sqlite-vec.h"

#include <assert.h>
#include <errno.h>
#include <float.h>
#include <inttypes.h>
#include <limits.h>
#include <math.h>
#include <stdbool.h>
#include <stdint.h>
#include <stdio.h>
#include <stdlib.h>
#include <string.h>

#ifndef SQLITE_CORE
#include "sqlite3ext.h"
SQLITE_EXTENSION_INIT1
#else
#include "sqlite3.h"
#endif

#ifndef SQLITE_VEC_ENABLE_DISKANN
#define SQLITE_VEC_ENABLE_DISKANN 1
#endif

// Use baseline NEON only when the compiler target already provides it.
// Isolate newer x86 instructions in runtime-checked functions.
#if defined(SQLITE_VEC_OMIT_SIMD)
#undef SQLITE_VEC_ENABLE_NEON
#undef SQLITE_VEC_ENABLE_AVX
#elif defined(__aarch64__) && defined(__ARM_NEON)
#define SQLITE_VEC_ENABLE_NEON 1
#elif defined(__x86_64__) && (defined(__GNUC__) || defined(__clang__))
#define SQLITE_VEC_ENABLE_AVX 1
#endif

typedef int8_t i8;
typedef uint8_t u8;
typedef int16_t i16;
typedef int32_t i32;
typedef sqlite3_int64 i64;
typedef uint32_t u32;
typedef uint64_t u64;
typedef float f32;
typedef size_t usize;

#ifndef UNUSED_PARAMETER
#define UNUSED_PARAMETER(X) (void)(X)
#endif

// sqlite3_vtab_in() was added in SQLite version 3.38 (2022-02-22)
// https://www.sqlite.org/changes.html#version_3_38_0
#if SQLITE_VERSION_NUMBER >= 3038000
#define COMPILER_SUPPORTS_VTAB_IN 1
#endif

// Production opt-in is limited to the qualified target. CI can exercise the
// integer implementation independently on other native builders.
#if SQLITE_VEC_ENABLE_EXACT_FLAT && defined(__APPLE__) && defined(__aarch64__)
#include <TargetConditionals.h>
#if TARGET_OS_OSX && !TARGET_OS_MACCATALYST && !TARGET_OS_SIMULATOR
#define VEC_EXACT_ADAPTIVE 1
#endif
#endif
#if COMPILER_SUPPORTS_VTAB_IN &&                                               \
    (VEC_EXACT_ADAPTIVE || SQLITE_VEC_TEST_EXACT_PORTABLE)
#define VEC_EXACT_FLAT 1
#if defined(__FAST_MATH__)
#error "Exact flat retrieval requires standard floating-point semantics"
#endif
#endif

#ifndef SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
#define SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE 0
#endif

#ifndef SQLITE_VEC_ENABLE_HNSW
#define SQLITE_VEC_ENABLE_HNSW 1
#endif

#ifndef SQLITE_SUBTYPE
#define SQLITE_SUBTYPE 0x000100000
#endif

#ifndef SQLITE_RESULT_SUBTYPE
#define SQLITE_RESULT_SUBTYPE 0x001000000
#endif

#ifndef SQLITE_INDEX_CONSTRAINT_LIMIT
#define SQLITE_INDEX_CONSTRAINT_LIMIT 73
#endif

#ifndef SQLITE_INDEX_CONSTRAINT_OFFSET
#define SQLITE_INDEX_CONSTRAINT_OFFSET 74
#endif

#define countof(x) (sizeof(x) / sizeof((x)[0]))
#define min(a, b) (((a) <= (b)) ? (a) : (b))

// Locale-independent strtod for parsing JSON floats.
// strtod(3) respects LC_NUMERIC, so "1.5" fails in French/German locales
// where the decimal separator is a comma. This parser always uses '.'.
static double strtod_c(const char *str, char **endptr) {
  const char *p = str;
  double result = 0.0;
  int sign = 1;
  int has_digits = 0;

  while (*p == ' ' || *p == '\t' || *p == '\n' || *p == '\r') {
    p++;
  }

  if (*p == '-') {
    sign = -1;
    p++;
  } else if (*p == '+') {
    p++;
  }

  while (*p >= '0' && *p <= '9') {
    result = result * 10.0 + (*p - '0');
    p++;
    has_digits = 1;
  }

  if (*p == '.') {
    double fraction = 0.0;
    double divisor = 1.0;
    p++;
    while (*p >= '0' && *p <= '9') {
      fraction = fraction * 10.0 + (*p - '0');
      divisor *= 10.0;
      p++;
      has_digits = 1;
    }
    result += fraction / divisor;
  }

  if ((*p == 'e' || *p == 'E') && has_digits) {
    int exp_sign = 1;
    int exponent = 0;
    p++;
    if (*p == '-') {
      exp_sign = -1;
      p++;
    } else if (*p == '+') {
      p++;
    }
    while (*p >= '0' && *p <= '9') {
      exponent = exponent * 10 + (*p - '0');
      p++;
    }
    if (exponent > 0) {
      double exp_mult = pow(10.0, (double)exponent);
      if (exp_sign == 1) {
        result *= exp_mult;
      } else {
        result /= exp_mult;
      }
    }
  }

  if (endptr) {
    *endptr = (char *)(has_digits ? p : str);
  }

  if (result == HUGE_VAL || result == -HUGE_VAL) {
    errno = ERANGE;
  }

  return sign * result;
}

#ifndef SQLITE_VEC_ENABLE_RESCORE
#define SQLITE_VEC_ENABLE_RESCORE 1
#endif

enum VectorElementType {
  // clang-format off
  SQLITE_VEC_ELEMENT_TYPE_FLOAT32 = 223 + 0,
  SQLITE_VEC_ELEMENT_TYPE_BIT     = 223 + 1,
  SQLITE_VEC_ELEMENT_TYPE_INT8    = 223 + 2,
  // clang-format on
};

static double l2_float_wide(const f32 *a, const f32 *b, size_t dims) {
  double sum = 0.0;
  for (size_t i = 0; i < dims; i++) {
    double diff = (double)a[i] - (double)b[i];
    sum += diff * diff;
  }
  return sqrt(sum);
}

static f32 l2_float_rank_distance(double distance) {
  return distance > FLT_MAX ? INFINITY : (f32)distance;
}

#if defined(SQLITE_VEC_ENABLE_NEON) || defined(SQLITE_VEC_ENABLE_AVX)
static f32 l2_float_finish(f32 sum, const void *a, const void *b, size_t dims) {
  // A small sum can have lost precision in the squared differences. A large
  // sum can overflow even when its root fits in float32. Retry both in double.
  if (sum >= FLT_MIN * (f32)dims && sum <= FLT_MAX) {
    return sqrt(sum);
  }
  return l2_float_rank_distance(l2_float_wide(a, b, dims));
}
#endif

#ifdef SQLITE_VEC_ENABLE_AVX
#include <cpuid.h>
#include <immintrin.h>
#define PORTABLE_ALIGN32 __attribute__((aligned(32)))
#define PORTABLE_ALIGN64 __attribute__((aligned(64)))

enum {
  VEC_X86_FEATURES_KNOWN = 1,
  VEC_X86_AVX = 2,
  VEC_X86_AVX2 = 4,
};

__attribute__((target("xsave")))
static int vec_x86_os_has_ymm(void) {
  // XCR0 bits 1 and 2 indicate that the OS saves XMM and YMM state.
  return (_xgetbv(0) & 6) == 6;
}

static unsigned int vec_x86_features(void) {
  static unsigned int cached;
  unsigned int features = __atomic_load_n(&cached, __ATOMIC_RELAXED);
  if (features) return features;

  unsigned int eax, ebx, ecx, edx;
  features = VEC_X86_FEATURES_KNOWN;
  if (__get_cpuid(1, &eax, &ebx, &ecx, &edx) &&
      (ecx & (bit_AVX | bit_OSXSAVE)) == (bit_AVX | bit_OSXSAVE) &&
      vec_x86_os_has_ymm()) {
    features |= VEC_X86_AVX;
    if (__get_cpuid_count(7, 0, &eax, &ebx, &ecx, &edx) && (ebx & bit_AVX2)) {
      features |= VEC_X86_AVX2;
    }
  }
  __atomic_store_n(&cached, features, __ATOMIC_RELAXED);
  return features;
}

__attribute__((target("avx")))
static f32 l2_sqr_float_avx(const void *pVect1v, const void *pVect2v,
                            const void *qty_ptr) {
  f32 *pVect1 = (f32 *)pVect1v;
  f32 *pVect2 = (f32 *)pVect2v;
  size_t qty = *((size_t *)qty_ptr);
  f32 PORTABLE_ALIGN32 TmpRes[8];
  size_t qty16 = qty >> 4;

  const f32 *pEnd1 = pVect1 + (qty16 << 4);

  __m256 diff, v1, v2;
  __m256 sum = _mm256_set1_ps(0);

  while (pVect1 < pEnd1) {
    v1 = _mm256_loadu_ps(pVect1);
    pVect1 += 8;
    v2 = _mm256_loadu_ps(pVect2);
    pVect2 += 8;
    diff = _mm256_sub_ps(v1, v2);
    sum = _mm256_add_ps(sum, _mm256_mul_ps(diff, diff));

    v1 = _mm256_loadu_ps(pVect1);
    pVect1 += 8;
    v2 = _mm256_loadu_ps(pVect2);
    pVect2 += 8;
    diff = _mm256_sub_ps(v1, v2);
    sum = _mm256_add_ps(sum, _mm256_mul_ps(diff, diff));
  }

  _mm256_store_ps(TmpRes, sum);
  f32 sum_scalar = TmpRes[0] + TmpRes[1] + TmpRes[2] + TmpRes[3] +
                   TmpRes[4] + TmpRes[5] + TmpRes[6] + TmpRes[7];
  return l2_float_finish(sum_scalar, pVect1v, pVect2v, qty);
}
#endif

#ifdef SQLITE_VEC_ENABLE_NEON
#include <arm_neon.h>

#define PORTABLE_ALIGN32 __attribute__((aligned(32)))

// thx https://github.com/nmslib/hnswlib/pull/299/files
static f32 l2_sqr_float_neon(const void *pVect1v, const void *pVect2v,
                             const void *qty_ptr) {
  f32 *pVect1 = (f32 *)pVect1v;
  f32 *pVect2 = (f32 *)pVect2v;
  size_t qty = *((size_t *)qty_ptr);
  size_t qty16 = qty >> 4;

  const f32 *pEnd1 = pVect1 + (qty16 << 4);

  float32x4_t diff, v1, v2;
  float32x4_t sum0 = vdupq_n_f32(0);
  float32x4_t sum1 = vdupq_n_f32(0);
  float32x4_t sum2 = vdupq_n_f32(0);
  float32x4_t sum3 = vdupq_n_f32(0);

  while (pVect1 < pEnd1) {
    v1 = vld1q_f32(pVect1);
    pVect1 += 4;
    v2 = vld1q_f32(pVect2);
    pVect2 += 4;
    diff = vsubq_f32(v1, v2);
    sum0 = vfmaq_f32(sum0, diff, diff);

    v1 = vld1q_f32(pVect1);
    pVect1 += 4;
    v2 = vld1q_f32(pVect2);
    pVect2 += 4;
    diff = vsubq_f32(v1, v2);
    sum1 = vfmaq_f32(sum1, diff, diff);

    v1 = vld1q_f32(pVect1);
    pVect1 += 4;
    v2 = vld1q_f32(pVect2);
    pVect2 += 4;
    diff = vsubq_f32(v1, v2);
    sum2 = vfmaq_f32(sum2, diff, diff);

    v1 = vld1q_f32(pVect1);
    pVect1 += 4;
    v2 = vld1q_f32(pVect2);
    pVect2 += 4;
    diff = vsubq_f32(v1, v2);
    sum3 = vfmaq_f32(sum3, diff, diff);
  }

  f32 sum_scalar =
      vaddvq_f32(vaddq_f32(vaddq_f32(sum0, sum1), vaddq_f32(sum2, sum3)));
  const f32 *pEnd2 = pVect1 + (qty - (qty16 << 4));
  while (pVect1 < pEnd2) {
    f32 diff = *pVect1 - *pVect2;
    sum_scalar += diff * diff;
    pVect1++;
    pVect2++;
  }

  return l2_float_finish(sum_scalar, pVect1v, pVect2v, qty);
}

#ifdef SQLITE_VEC_TEST
static i64 g_l2_cutoff_vectors_skipped = 0;
static i64 g_l2_cutoff_dims_skipped = 0;
#endif

static f32 l2_sqr_float_neon_cutoff(const void *pVect1v, const void *pVect2v,
                                    size_t qty, f32 cutoff_sqr, int *pSkipped) {
  const f32 *pVect1 = (const f32 *)pVect1v;
  const f32 *pVect2 = (const f32 *)pVect2v;
  size_t rem = qty;

  float32x4_t sum0 = vdupq_n_f32(0);
  float32x4_t sum1 = vdupq_n_f32(0);
  float32x4_t sum2 = vdupq_n_f32(0);
  float32x4_t sum3 = vdupq_n_f32(0);

  while (rem >= 16) {
    size_t blk = rem >= 64 ? 4 : (rem >> 4);
    for (size_t b = 0; b < blk; b++) {
      float32x4_t v1 = vld1q_f32(pVect1);
      float32x4_t v2 = vld1q_f32(pVect2);
      float32x4_t diff = vsubq_f32(v1, v2);
      sum0 = vfmaq_f32(sum0, diff, diff);
      pVect1 += 4; pVect2 += 4;

      v1 = vld1q_f32(pVect1); v2 = vld1q_f32(pVect2);
      diff = vsubq_f32(v1, v2);
      sum1 = vfmaq_f32(sum1, diff, diff);
      pVect1 += 4; pVect2 += 4;

      v1 = vld1q_f32(pVect1); v2 = vld1q_f32(pVect2);
      diff = vsubq_f32(v1, v2);
      sum2 = vfmaq_f32(sum2, diff, diff);
      pVect1 += 4; pVect2 += 4;

      v1 = vld1q_f32(pVect1); v2 = vld1q_f32(pVect2);
      diff = vsubq_f32(v1, v2);
      sum3 = vfmaq_f32(sum3, diff, diff);
      pVect1 += 4; pVect2 += 4;
    }
    rem -= blk << 4;
    if (rem > 0) {
      f32 partial =
          vaddvq_f32(vaddq_f32(vaddq_f32(sum0, sum1), vaddq_f32(sum2, sum3)));
      if (partial > cutoff_sqr) {
        if (!isfinite(partial)) {
          return l2_float_rank_distance(l2_float_wide(pVect1v, pVect2v, qty));
        }
        *pSkipped = 1;
#ifdef SQLITE_VEC_TEST
        g_l2_cutoff_vectors_skipped++;
        g_l2_cutoff_dims_skipped += (i64)rem;
#endif
        return FLT_MAX;
      }
    }
  }

  f32 sum_scalar =
      vaddvq_f32(vaddq_f32(vaddq_f32(sum0, sum1), vaddq_f32(sum2, sum3)));
  for (size_t i = 0; i < rem; i++) {
    f32 diff = pVect1[i] - pVect2[i];
    sum_scalar += diff * diff;
  }
  return l2_float_finish(sum_scalar, pVect1v, pVect2v, qty);
}

// Sums are kept in double, as distance_cosine_float() keeps them: each
// float32x4 load is widened to two float64x2 halves before it is multiplied
// and added.
static f32 cosine_float_neon(const void *pVect1v, const void *pVect2v,
                              const void *qty_ptr) {
  f32 *pVect1 = (f32 *)pVect1v;
  f32 *pVect2 = (f32 *)pVect2v;
  size_t qty = *((size_t *)qty_ptr);
  size_t qty16 = qty >> 4;
  const f32 *pEnd1 = pVect1 + (qty16 << 4);

  float64x2_t dot0 = vdupq_n_f64(0), dot1 = vdupq_n_f64(0);
  float64x2_t dot2 = vdupq_n_f64(0), dot3 = vdupq_n_f64(0);
  float64x2_t amag0 = vdupq_n_f64(0), amag1 = vdupq_n_f64(0);
  float64x2_t amag2 = vdupq_n_f64(0), amag3 = vdupq_n_f64(0);
  float64x2_t bmag0 = vdupq_n_f64(0), bmag1 = vdupq_n_f64(0);
  float64x2_t bmag2 = vdupq_n_f64(0), bmag3 = vdupq_n_f64(0);

  while (pVect1 < pEnd1) {
    float32x4_t v1, v2;
    float64x2_t a, b;

    v1 = vld1q_f32(pVect1); pVect1 += 4;
    v2 = vld1q_f32(pVect2); pVect2 += 4;
    a = vcvt_f64_f32(vget_low_f32(v1));
    b = vcvt_f64_f32(vget_low_f32(v2));
    dot0 = vfmaq_f64(dot0, a, b);
    amag0 = vfmaq_f64(amag0, a, a);
    bmag0 = vfmaq_f64(bmag0, b, b);
    a = vcvt_high_f64_f32(v1);
    b = vcvt_high_f64_f32(v2);
    dot0 = vfmaq_f64(dot0, a, b);
    amag0 = vfmaq_f64(amag0, a, a);
    bmag0 = vfmaq_f64(bmag0, b, b);

    v1 = vld1q_f32(pVect1); pVect1 += 4;
    v2 = vld1q_f32(pVect2); pVect2 += 4;
    a = vcvt_f64_f32(vget_low_f32(v1));
    b = vcvt_f64_f32(vget_low_f32(v2));
    dot1 = vfmaq_f64(dot1, a, b);
    amag1 = vfmaq_f64(amag1, a, a);
    bmag1 = vfmaq_f64(bmag1, b, b);
    a = vcvt_high_f64_f32(v1);
    b = vcvt_high_f64_f32(v2);
    dot1 = vfmaq_f64(dot1, a, b);
    amag1 = vfmaq_f64(amag1, a, a);
    bmag1 = vfmaq_f64(bmag1, b, b);

    v1 = vld1q_f32(pVect1); pVect1 += 4;
    v2 = vld1q_f32(pVect2); pVect2 += 4;
    a = vcvt_f64_f32(vget_low_f32(v1));
    b = vcvt_f64_f32(vget_low_f32(v2));
    dot2 = vfmaq_f64(dot2, a, b);
    amag2 = vfmaq_f64(amag2, a, a);
    bmag2 = vfmaq_f64(bmag2, b, b);
    a = vcvt_high_f64_f32(v1);
    b = vcvt_high_f64_f32(v2);
    dot2 = vfmaq_f64(dot2, a, b);
    amag2 = vfmaq_f64(amag2, a, a);
    bmag2 = vfmaq_f64(bmag2, b, b);

    v1 = vld1q_f32(pVect1); pVect1 += 4;
    v2 = vld1q_f32(pVect2); pVect2 += 4;
    a = vcvt_f64_f32(vget_low_f32(v1));
    b = vcvt_f64_f32(vget_low_f32(v2));
    dot3 = vfmaq_f64(dot3, a, b);
    amag3 = vfmaq_f64(amag3, a, a);
    bmag3 = vfmaq_f64(bmag3, b, b);
    a = vcvt_high_f64_f32(v1);
    b = vcvt_high_f64_f32(v2);
    dot3 = vfmaq_f64(dot3, a, b);
    amag3 = vfmaq_f64(amag3, a, a);
    bmag3 = vfmaq_f64(bmag3, b, b);
  }

  double dot_s = vaddvq_f64(vaddq_f64(vaddq_f64(dot0, dot1), vaddq_f64(dot2, dot3)));
  double amag_s = vaddvq_f64(vaddq_f64(vaddq_f64(amag0, amag1), vaddq_f64(amag2, amag3)));
  double bmag_s = vaddvq_f64(vaddq_f64(vaddq_f64(bmag0, bmag1), vaddq_f64(bmag2, bmag3)));

  const f32 *pEnd2 = pVect1 + (qty - (qty16 << 4));
  while (pVect1 < pEnd2) {
    dot_s += (double)*pVect1 * (double)*pVect2;
    amag_s += (double)*pVect1 * (double)*pVect1;
    bmag_s += (double)*pVect2 * (double)*pVect2;
    pVect1++; pVect2++;
  }

  return 1 - (dot_s / (sqrt(amag_s) * sqrt(bmag_s)));
}

static f32 l2_sqr_int8_neon(const void *pVect1v, const void *pVect2v,
                            const void *qty_ptr) {
  i8 *pVect1 = (i8 *)pVect1v;
  i8 *pVect2 = (i8 *)pVect2v;
  size_t qty = *((size_t *)qty_ptr);

  const i8 *pEnd1 = pVect1 + qty;
  i32 sum_scalar = 0;

  while (pVect1 < pEnd1 - 7) {
    // loading 8 at a time
    int8x8_t v1 = vld1_s8(pVect1);
    int8x8_t v2 = vld1_s8(pVect2);
    pVect1 += 8;
    pVect2 += 8;

    // widen i8 to i16 for subtraction
    int16x8_t v1_wide = vmovl_s8(v1);
    int16x8_t v2_wide = vmovl_s8(v2);
    int16x8_t diff = vsubq_s16(v1_wide, v2_wide);

    // widening multiply: i16*i16 -> i32 to avoid i16 overflow
    // (diff can be up to 255, so diff*diff can be up to 65025 > INT16_MAX)
    int32x4_t sq_lo = vmull_s16(vget_low_s16(diff), vget_low_s16(diff));
    int32x4_t sq_hi = vmull_s16(vget_high_s16(diff), vget_high_s16(diff));
    int32x4_t sum = vaddq_s32(sq_lo, sq_hi);

    sum_scalar += vgetq_lane_s32(sum, 0) + vgetq_lane_s32(sum, 1) +
                  vgetq_lane_s32(sum, 2) + vgetq_lane_s32(sum, 3);
  }

  // handle leftovers
  while (pVect1 < pEnd1) {
    i16 diff = (i16)*pVect1 - (i16)*pVect2;
    sum_scalar += diff * diff;
    pVect1++;
    pVect2++;
  }

  return sqrtf(sum_scalar);
}

static i32 l1_int8_neon(const void *pVect1v, const void *pVect2v,
                        const void *qty_ptr) {
  i8 *pVect1 = (i8 *)pVect1v;
  i8 *pVect2 = (i8 *)pVect2v;
  size_t qty = *((size_t *)qty_ptr);

  const int8_t *pEnd1 = pVect1 + qty;

  uint32x4_t acc1 = vdupq_n_u32(0);
  uint32x4_t acc2 = vdupq_n_u32(0);
  uint32x4_t acc3 = vdupq_n_u32(0);
  uint32x4_t acc4 = vdupq_n_u32(0);

  while (pVect1 < pEnd1 - 63) {
    int8x16_t v1 = vld1q_s8(pVect1);
    int8x16_t v2 = vld1q_s8(pVect2);
    // Absolute differences can reach 255, so widen them as unsigned bytes.
    uint8x16_t diff1 = vreinterpretq_u8_s8(vabdq_s8(v1, v2));
    acc1 = vaddq_u32(acc1, vpaddlq_u16(vpaddlq_u8(diff1)));

    v1 = vld1q_s8(pVect1 + 16);
    v2 = vld1q_s8(pVect2 + 16);
    uint8x16_t diff2 = vreinterpretq_u8_s8(vabdq_s8(v1, v2));
    acc2 = vaddq_u32(acc2, vpaddlq_u16(vpaddlq_u8(diff2)));

    v1 = vld1q_s8(pVect1 + 32);
    v2 = vld1q_s8(pVect2 + 32);
    uint8x16_t diff3 = vreinterpretq_u8_s8(vabdq_s8(v1, v2));
    acc3 = vaddq_u32(acc3, vpaddlq_u16(vpaddlq_u8(diff3)));

    v1 = vld1q_s8(pVect1 + 48);
    v2 = vld1q_s8(pVect2 + 48);
    uint8x16_t diff4 = vreinterpretq_u8_s8(vabdq_s8(v1, v2));
    acc4 = vaddq_u32(acc4, vpaddlq_u16(vpaddlq_u8(diff4)));

    pVect1 += 64;
    pVect2 += 64;
  }

  while (pVect1 < pEnd1 - 15) {
    int8x16_t v1 = vld1q_s8(pVect1);
    int8x16_t v2 = vld1q_s8(pVect2);
    uint8x16_t diff = vreinterpretq_u8_s8(vabdq_s8(v1, v2));
    acc1 = vaddq_u32(acc1, vpaddlq_u16(vpaddlq_u8(diff)));
    pVect1 += 16;
    pVect2 += 16;
  }

  uint32x4_t acc = vaddq_u32(vaddq_u32(acc1, acc2), vaddq_u32(acc3, acc4));

  int32_t sum = 0;
  while (pVect1 < pEnd1) {
    int32_t diff = abs((int32_t)*pVect1 - (int32_t)*pVect2);
    sum += diff;
    pVect1++;
    pVect2++;
  }

  return vaddvq_u32(acc) + sum;
}

static double l1_f32_neon(const void *pVect1v, const void *pVect2v,
                          const void *qty_ptr) {
  f32 *pVect1 = (f32 *)pVect1v;
  f32 *pVect2 = (f32 *)pVect2v;
  size_t qty = *((size_t *)qty_ptr);

  const f32 *pEnd1 = pVect1 + qty;
  float64x2_t acc = vdupq_n_f64(0);

  while (pVect1 < pEnd1 - 3) {
    float32x4_t v1 = vld1q_f32(pVect1);
    float32x4_t v2 = vld1q_f32(pVect2);
    pVect1 += 4;
    pVect2 += 4;

    // f32x4 -> f64x2 pad for overflow
    float64x2_t low_diff = vabdq_f64(vcvt_f64_f32(vget_low_f32(v1)),
                                     vcvt_f64_f32(vget_low_f32(v2)));
    float64x2_t high_diff =
        vabdq_f64(vcvt_high_f64_f32(v1), vcvt_high_f64_f32(v2));

    acc = vaddq_f64(acc, vaddq_f64(low_diff, high_diff));
  }

  double sum = 0;
  while (pVect1 < pEnd1) {
    sum += fabs((double)*pVect1 - (double)*pVect2);
    pVect1++;
    pVect2++;
  }

  return vaddvq_f64(acc) + sum;
}
#endif

static f32 l2_sqr_int8(const void *pA, const void *pB, const void *pD) {
  i8 *a = (i8 *)pA;
  i8 *b = (i8 *)pB;
  size_t d = *((size_t *)pD);

  f32 res = 0;
  for (size_t i = 0; i < d; i++) {
    f32 t = *a - *b;
    a++;
    b++;
    res += t * t;
  }
  return sqrt(res);
}

static f32 distance_l2_sqr_float(const void *a, const void *b, const void *d) {
#ifdef SQLITE_VEC_ENABLE_NEON
  if ((*(const size_t *)d) > 16) {
    return l2_sqr_float_neon(a, b, d);
  }
#endif
#ifdef SQLITE_VEC_ENABLE_AVX
  if ((*(const size_t *)d) % 16 == 0 && (vec_x86_features() & VEC_X86_AVX)) {
    return l2_sqr_float_avx(a, b, d);
  }
#endif
  return l2_float_rank_distance(l2_float_wide(a, b, *(const size_t *)d));
}

static f32 distance_l2_sqr_int8(const void *a, const void *b, const void *d) {
#ifdef SQLITE_VEC_ENABLE_NEON
  if ((*(const size_t *)d) > 7) {
    return l2_sqr_int8_neon(a, b, d);
  }
#endif
  return l2_sqr_int8(a, b, d);
}

static i32 l1_int8(const void *pA, const void *pB, const void *pD) {
  i8 *a = (i8 *)pA;
  i8 *b = (i8 *)pB;
  size_t d = *((size_t *)pD);

  i32 res = 0;
  for (size_t i = 0; i < d; i++) {
    res += abs(*a - *b);
    a++;
    b++;
  }

  return res;
}

static i32 distance_l1_int8(const void *a, const void *b, const void *d) {
#ifdef SQLITE_VEC_ENABLE_NEON
  if ((*(const size_t *)d) > 15) {
    return l1_int8_neon(a, b, d);
  }
#endif
  return l1_int8(a, b, d);
}

static double l1_f32(const void *pA, const void *pB, const void *pD) {
  f32 *a = (f32 *)pA;
  f32 *b = (f32 *)pB;
  size_t d = *((size_t *)pD);

  double res = 0;
  for (size_t i = 0; i < d; i++) {
    res += fabs((double)*a - (double)*b);
    a++;
    b++;
  }

  return res;
}

static double distance_l1_f32(const void *a, const void *b, const void *d) {
#ifdef SQLITE_VEC_ENABLE_NEON
  if ((*(const size_t *)d) > 3) {
    return l1_f32_neon(a, b, d);
  }
#endif
  return l1_f32(a, b, d);
}

#ifdef SQLITE_VEC_ENABLE_NEON
/**
 * Single-precision NEON cosine. Fast, but squares of very small (or large)
 * elements underflow (or overflow) f32. Returns 0 and leaves *out untouched
 * when that may have happened, so the caller can fall back to the double
 * kernel; returns 1 otherwise.
 */
static int cosine_float_neon_f32(const f32 *a, const f32 *b, size_t n, f32 *out) {
  float32x4_t dot0 = vdupq_n_f32(0), dot1 = vdupq_n_f32(0);
  float32x4_t aa0 = vdupq_n_f32(0), aa1 = vdupq_n_f32(0);
  float32x4_t bb0 = vdupq_n_f32(0), bb1 = vdupq_n_f32(0);
  size_t i = 0;
  for (; i + 8 <= n; i += 8) {
    float32x4_t x0 = vld1q_f32(a + i), y0 = vld1q_f32(b + i);
    float32x4_t x1 = vld1q_f32(a + i + 4), y1 = vld1q_f32(b + i + 4);
    dot0 = vfmaq_f32(dot0, x0, y0);
    dot1 = vfmaq_f32(dot1, x1, y1);
    aa0 = vfmaq_f32(aa0, x0, x0);
    aa1 = vfmaq_f32(aa1, x1, x1);
    bb0 = vfmaq_f32(bb0, y0, y0);
    bb1 = vfmaq_f32(bb1, y1, y1);
  }
  f32 dot = vaddvq_f32(vaddq_f32(dot0, dot1));
  f32 aa = vaddvq_f32(vaddq_f32(aa0, aa1));
  f32 bb = vaddvq_f32(vaddq_f32(bb0, bb1));
  for (; i < n; i++) {
    dot += a[i] * b[i];
    aa += a[i] * a[i];
    bb += b[i] * b[i];
  }
  // aa/bb >= 1e-30 rules out underflow that matters; finiteness rules out
  // overflow. Anything else goes to the exact double kernel.
  if (!(aa >= 1e-30f && bb >= 1e-30f && isfinite(aa) && isfinite(bb) && isfinite(dot)))
    return 0;
  *out = (f32)(1.0 - (double)dot / (sqrt((double)aa) * sqrt((double)bb)));
  return 1;
}
#endif

static f32 distance_cosine_float(const void *pVect1v, const void *pVect2v,
                                 const void *qty_ptr) {
#ifdef SQLITE_VEC_ENABLE_NEON
  if ((*(const size_t *)qty_ptr) > 16) {
    f32 d;
    if (cosine_float_neon_f32(pVect1v, pVect2v, *(const size_t *)qty_ptr, &d)) return d;
    return cosine_float_neon(pVect1v, pVect2v, qty_ptr);
  }
#endif
  f32 *pVect1 = (f32 *)pVect1v;
  f32 *pVect2 = (f32 *)pVect2v;
  size_t qty = *((size_t *)qty_ptr);

  // Accumulate in double: the square of a small (or large) f32 element
  // underflows (or overflows) f32, which made the magnitude 0 (or Inf) and
  // the distance +-Inf, NaN or plain wrong for nonzero finite vectors. Every
  // f32 product is representable in double.
  double dot = 0;
  double aMag = 0;
  double bMag = 0;
  for (size_t i = 0; i < qty; i++) {
    dot += (double)*pVect1 * (double)*pVect2;
    aMag += (double)*pVect1 * (double)*pVect1;
    bMag += (double)*pVect2 * (double)*pVect2;
    pVect1++;
    pVect2++;
  }
  return 1 - (dot / (sqrt(aMag) * sqrt(bMag)));
}
static f32 cosine_int8(const void *pA, const void *pB, const void *pD) {
  i8 *a = (i8 *)pA;
  i8 *b = (i8 *)pB;
  size_t d = *((size_t *)pD);

  f32 dot = 0;
  f32 aMag = 0;
  f32 bMag = 0;
  for (size_t i = 0; i < d; i++) {
    dot += *a * *b;
    aMag += *a * *a;
    bMag += *b * *b;
    a++;
    b++;
  }
  return 1 - (dot / (sqrt(aMag) * sqrt(bMag)));
}

#ifdef SQLITE_VEC_ENABLE_NEON
// Products of int8 elements are summed exactly: a 32-bit lane holds one pass's
// products, but 131,072 squares of -128 overflow a 32-bit sum, so each pass's
// lanes are added into 64-bit lanes.
static f32 cosine_int8_neon(const void *pA, const void *pB, const void *pD) {
  const i8 *a = (const i8 *)pA;
  const i8 *b = (const i8 *)pB;
  size_t d = *((const size_t *)pD);
  const i8 *aEnd = a + d;

  int64x2_t dot_acc = vdupq_n_s64(0);
  int64x2_t aMag_acc = vdupq_n_s64(0);
  int64x2_t bMag_acc = vdupq_n_s64(0);

  while (a < aEnd - 31) {
    int32x4_t dot_acc1 = vdupq_n_s32(0);
    int32x4_t dot_acc2 = vdupq_n_s32(0);
    int32x4_t aMag_acc1 = vdupq_n_s32(0);
    int32x4_t aMag_acc2 = vdupq_n_s32(0);
    int32x4_t bMag_acc1 = vdupq_n_s32(0);
    int32x4_t bMag_acc2 = vdupq_n_s32(0);
    int8x16_t va1 = vld1q_s8(a);
    int8x16_t vb1 = vld1q_s8(b);
    int16x8_t a1_lo = vmovl_s8(vget_low_s8(va1));
    int16x8_t a1_hi = vmovl_s8(vget_high_s8(va1));
    int16x8_t b1_lo = vmovl_s8(vget_low_s8(vb1));
    int16x8_t b1_hi = vmovl_s8(vget_high_s8(vb1));

    dot_acc1 = vmlal_s16(dot_acc1, vget_low_s16(a1_lo), vget_low_s16(b1_lo));
    dot_acc1 = vmlal_s16(dot_acc1, vget_high_s16(a1_lo), vget_high_s16(b1_lo));
    dot_acc2 = vmlal_s16(dot_acc2, vget_low_s16(a1_hi), vget_low_s16(b1_hi));
    dot_acc2 = vmlal_s16(dot_acc2, vget_high_s16(a1_hi), vget_high_s16(b1_hi));

    aMag_acc1 = vmlal_s16(aMag_acc1, vget_low_s16(a1_lo), vget_low_s16(a1_lo));
    aMag_acc1 = vmlal_s16(aMag_acc1, vget_high_s16(a1_lo), vget_high_s16(a1_lo));
    aMag_acc2 = vmlal_s16(aMag_acc2, vget_low_s16(a1_hi), vget_low_s16(a1_hi));
    aMag_acc2 = vmlal_s16(aMag_acc2, vget_high_s16(a1_hi), vget_high_s16(a1_hi));

    bMag_acc1 = vmlal_s16(bMag_acc1, vget_low_s16(b1_lo), vget_low_s16(b1_lo));
    bMag_acc1 = vmlal_s16(bMag_acc1, vget_high_s16(b1_lo), vget_high_s16(b1_lo));
    bMag_acc2 = vmlal_s16(bMag_acc2, vget_low_s16(b1_hi), vget_low_s16(b1_hi));
    bMag_acc2 = vmlal_s16(bMag_acc2, vget_high_s16(b1_hi), vget_high_s16(b1_hi));

    int8x16_t va2 = vld1q_s8(a + 16);
    int8x16_t vb2 = vld1q_s8(b + 16);
    int16x8_t a2_lo = vmovl_s8(vget_low_s8(va2));
    int16x8_t a2_hi = vmovl_s8(vget_high_s8(va2));
    int16x8_t b2_lo = vmovl_s8(vget_low_s8(vb2));
    int16x8_t b2_hi = vmovl_s8(vget_high_s8(vb2));

    dot_acc1 = vmlal_s16(dot_acc1, vget_low_s16(a2_lo), vget_low_s16(b2_lo));
    dot_acc1 = vmlal_s16(dot_acc1, vget_high_s16(a2_lo), vget_high_s16(b2_lo));
    dot_acc2 = vmlal_s16(dot_acc2, vget_low_s16(a2_hi), vget_low_s16(b2_hi));
    dot_acc2 = vmlal_s16(dot_acc2, vget_high_s16(a2_hi), vget_high_s16(b2_hi));

    aMag_acc1 = vmlal_s16(aMag_acc1, vget_low_s16(a2_lo), vget_low_s16(a2_lo));
    aMag_acc1 = vmlal_s16(aMag_acc1, vget_high_s16(a2_lo), vget_high_s16(a2_lo));
    aMag_acc2 = vmlal_s16(aMag_acc2, vget_low_s16(a2_hi), vget_low_s16(a2_hi));
    aMag_acc2 = vmlal_s16(aMag_acc2, vget_high_s16(a2_hi), vget_high_s16(a2_hi));

    bMag_acc1 = vmlal_s16(bMag_acc1, vget_low_s16(b2_lo), vget_low_s16(b2_lo));
    bMag_acc1 = vmlal_s16(bMag_acc1, vget_high_s16(b2_lo), vget_high_s16(b2_lo));
    bMag_acc2 = vmlal_s16(bMag_acc2, vget_low_s16(b2_hi), vget_low_s16(b2_hi));
    bMag_acc2 = vmlal_s16(bMag_acc2, vget_high_s16(b2_hi), vget_high_s16(b2_hi));

    dot_acc = vpadalq_s32(dot_acc, vaddq_s32(dot_acc1, dot_acc2));
    aMag_acc = vpadalq_s32(aMag_acc, vaddq_s32(aMag_acc1, aMag_acc2));
    bMag_acc = vpadalq_s32(bMag_acc, vaddq_s32(bMag_acc1, bMag_acc2));
    a += 32;
    b += 32;
  }

  while (a < aEnd - 15) {
    int32x4_t dot_acc1 = vdupq_n_s32(0);
    int32x4_t aMag_acc1 = vdupq_n_s32(0);
    int32x4_t bMag_acc1 = vdupq_n_s32(0);
    int8x16_t va = vld1q_s8(a);
    int8x16_t vb = vld1q_s8(b);
    int16x8_t a_lo = vmovl_s8(vget_low_s8(va));
    int16x8_t a_hi = vmovl_s8(vget_high_s8(va));
    int16x8_t b_lo = vmovl_s8(vget_low_s8(vb));
    int16x8_t b_hi = vmovl_s8(vget_high_s8(vb));

    dot_acc1 = vmlal_s16(dot_acc1, vget_low_s16(a_lo), vget_low_s16(b_lo));
    dot_acc1 = vmlal_s16(dot_acc1, vget_high_s16(a_lo), vget_high_s16(b_lo));
    dot_acc1 = vmlal_s16(dot_acc1, vget_low_s16(a_hi), vget_low_s16(b_hi));
    dot_acc1 = vmlal_s16(dot_acc1, vget_high_s16(a_hi), vget_high_s16(b_hi));

    aMag_acc1 = vmlal_s16(aMag_acc1, vget_low_s16(a_lo), vget_low_s16(a_lo));
    aMag_acc1 = vmlal_s16(aMag_acc1, vget_high_s16(a_lo), vget_high_s16(a_lo));
    aMag_acc1 = vmlal_s16(aMag_acc1, vget_low_s16(a_hi), vget_low_s16(a_hi));
    aMag_acc1 = vmlal_s16(aMag_acc1, vget_high_s16(a_hi), vget_high_s16(a_hi));

    bMag_acc1 = vmlal_s16(bMag_acc1, vget_low_s16(b_lo), vget_low_s16(b_lo));
    bMag_acc1 = vmlal_s16(bMag_acc1, vget_high_s16(b_lo), vget_high_s16(b_lo));
    bMag_acc1 = vmlal_s16(bMag_acc1, vget_low_s16(b_hi), vget_low_s16(b_hi));
    bMag_acc1 = vmlal_s16(bMag_acc1, vget_high_s16(b_hi), vget_high_s16(b_hi));

    dot_acc = vpadalq_s32(dot_acc, dot_acc1);
    aMag_acc = vpadalq_s32(aMag_acc, aMag_acc1);
    bMag_acc = vpadalq_s32(bMag_acc, bMag_acc1);
    a += 16;
    b += 16;
  }

  i64 dot = vaddvq_s64(dot_acc);
  i64 aMag = vaddvq_s64(aMag_acc);
  i64 bMag = vaddvq_s64(bMag_acc);

  while (a < aEnd) {
    dot += (i32)*a * (i32)*b;
    aMag += (i32)*a * (i32)*a;
    bMag += (i32)*b * (i32)*b;
    a++;
    b++;
  }

  return 1.0f - ((f32)dot / (sqrtf((f32)aMag) * sqrtf((f32)bMag)));
}
#endif

static f32 distance_cosine_int8(const void *a, const void *b, const void *d) {
#ifdef SQLITE_VEC_ENABLE_NEON
  if ((*(const size_t *)d) > 15) {
    return cosine_int8_neon(a, b, d);
  }
#endif
  return cosine_int8(a, b, d);
}

// https://github.com/facebookresearch/faiss/blob/77e2e79cd0a680adc343b9840dd865da724c579e/faiss/utils/hamming_distance/common.h#L34
static u8 hamdist_table[256] = {
    0, 1, 1, 2, 1, 2, 2, 3, 1, 2, 2, 3, 2, 3, 3, 4, 1, 2, 2, 3, 2, 3, 3, 4,
    2, 3, 3, 4, 3, 4, 4, 5, 1, 2, 2, 3, 2, 3, 3, 4, 2, 3, 3, 4, 3, 4, 4, 5,
    2, 3, 3, 4, 3, 4, 4, 5, 3, 4, 4, 5, 4, 5, 5, 6, 1, 2, 2, 3, 2, 3, 3, 4,
    2, 3, 3, 4, 3, 4, 4, 5, 2, 3, 3, 4, 3, 4, 4, 5, 3, 4, 4, 5, 4, 5, 5, 6,
    2, 3, 3, 4, 3, 4, 4, 5, 3, 4, 4, 5, 4, 5, 5, 6, 3, 4, 4, 5, 4, 5, 5, 6,
    4, 5, 5, 6, 5, 6, 6, 7, 1, 2, 2, 3, 2, 3, 3, 4, 2, 3, 3, 4, 3, 4, 4, 5,
    2, 3, 3, 4, 3, 4, 4, 5, 3, 4, 4, 5, 4, 5, 5, 6, 2, 3, 3, 4, 3, 4, 4, 5,
    3, 4, 4, 5, 4, 5, 5, 6, 3, 4, 4, 5, 4, 5, 5, 6, 4, 5, 5, 6, 5, 6, 6, 7,
    2, 3, 3, 4, 3, 4, 4, 5, 3, 4, 4, 5, 4, 5, 5, 6, 3, 4, 4, 5, 4, 5, 5, 6,
    4, 5, 5, 6, 5, 6, 6, 7, 3, 4, 4, 5, 4, 5, 5, 6, 4, 5, 5, 6, 5, 6, 6, 7,
    4, 5, 5, 6, 5, 6, 6, 7, 5, 6, 6, 7, 6, 7, 7, 8};

#ifdef SQLITE_VEC_ENABLE_NEON
static f32 distance_hamming_neon(const u8 *a, const u8 *b, size_t n_bytes) {
  const u8 *pEnd = a + n_bytes;

  uint32x4_t acc1 = vdupq_n_u32(0);
  uint32x4_t acc2 = vdupq_n_u32(0);
  uint32x4_t acc3 = vdupq_n_u32(0);
  uint32x4_t acc4 = vdupq_n_u32(0);

  while (a <= pEnd - 64) {
    uint8x16_t v1 = vld1q_u8(a);
    uint8x16_t v2 = vld1q_u8(b);
    acc1 = vaddq_u32(acc1, vpaddlq_u16(vpaddlq_u8(vcntq_u8(veorq_u8(v1, v2)))));

    v1 = vld1q_u8(a + 16);
    v2 = vld1q_u8(b + 16);
    acc2 = vaddq_u32(acc2, vpaddlq_u16(vpaddlq_u8(vcntq_u8(veorq_u8(v1, v2)))));

    v1 = vld1q_u8(a + 32);
    v2 = vld1q_u8(b + 32);
    acc3 = vaddq_u32(acc3, vpaddlq_u16(vpaddlq_u8(vcntq_u8(veorq_u8(v1, v2)))));

    v1 = vld1q_u8(a + 48);
    v2 = vld1q_u8(b + 48);
    acc4 = vaddq_u32(acc4, vpaddlq_u16(vpaddlq_u8(vcntq_u8(veorq_u8(v1, v2)))));

    a += 64;
    b += 64;
  }

  while (a <= pEnd - 16) {
    uint8x16_t v1 = vld1q_u8(a);
    uint8x16_t v2 = vld1q_u8(b);
    acc1 = vaddq_u32(acc1, vpaddlq_u16(vpaddlq_u8(vcntq_u8(veorq_u8(v1, v2)))));
    a += 16;
    b += 16;
  }

  acc1 = vaddq_u32(acc1, acc2);
  acc3 = vaddq_u32(acc3, acc4);
  acc1 = vaddq_u32(acc1, acc3);
  u32 sum = vaddvq_u32(acc1);

  while (a < pEnd) {
    sum += hamdist_table[*a ^ *b];
    a++;
    b++;
  }

  return (f32)sum;
}
#endif

#ifdef SQLITE_VEC_ENABLE_AVX
/**
 * AVX2 Hamming distance using VPSHUFB-based popcount.
 * Processes 32 bytes (256 bits) per iteration.
 */
__attribute__((target("avx2")))
static f32 distance_hamming_avx2(const u8 *a, const u8 *b, size_t n_bytes) {
  const u8 *pEnd = a + n_bytes;

  // VPSHUFB lookup table: popcount of low nibble
  const __m256i lookup = _mm256_setr_epi8(
      0,1,1,2,1,2,2,3,1,2,2,3,2,3,3,4,
      0,1,1,2,1,2,2,3,1,2,2,3,2,3,3,4);
  const __m256i low_mask = _mm256_set1_epi8(0x0f);

  __m256i acc = _mm256_setzero_si256();

  while (a <= pEnd - 32) {
    __m256i va = _mm256_loadu_si256((const __m256i *)a);
    __m256i vb = _mm256_loadu_si256((const __m256i *)b);
    __m256i xored = _mm256_xor_si256(va, vb);

    // VPSHUFB popcount: split into nibbles, lookup each
    __m256i lo = _mm256_and_si256(xored, low_mask);
    __m256i hi = _mm256_and_si256(_mm256_srli_epi16(xored, 4), low_mask);
    __m256i popcnt = _mm256_add_epi8(_mm256_shuffle_epi8(lookup, lo),
                                      _mm256_shuffle_epi8(lookup, hi));

    // Horizontal sum: u8 -> u64 via sad against zero
    acc = _mm256_add_epi64(acc, _mm256_sad_epu8(popcnt, _mm256_setzero_si256()));
    a += 32;
    b += 32;
  }

  // Horizontal sum of 4 x u64 lanes
  u64 tmp[4];
  _mm256_storeu_si256((__m256i *)tmp, acc);
  u32 sum = (u32)(tmp[0] + tmp[1] + tmp[2] + tmp[3]);

  // Scalar tail
  while (a < pEnd) {
    u8 x = *a ^ *b;
    x = x - ((x >> 1) & 0x55);
    x = (x & 0x33) + ((x >> 2) & 0x33);
    sum += (x + (x >> 4)) & 0x0F;
    a++;
    b++;
  }

  return (f32)sum;
}
#endif

static f32 distance_hamming_u8(u8 *a, u8 *b, size_t n) {
  int same = 0;
  for (unsigned long i = 0; i < n; i++) {
    same += hamdist_table[a[i] ^ b[i]];
  }
  return (f32)same;
}

#ifdef _MSC_VER
#if !defined(__clang__) && (defined(_M_ARM) || defined(_M_ARM64))
// From
// https://github.com/ngtcp2/ngtcp2/blob/b64f1e77b5e0d880b93d31f474147fae4a1d17cc/lib/ngtcp2_ringbuf.c,
// line 34-43
static unsigned int __builtin_popcountl(unsigned int x) {
  unsigned int c = 0;
  for (; x; ++c) {
    x &= x - 1;
  }
  return c;
}
#else
#include <intrin.h>
#define __builtin_popcountl __popcnt64
#endif
#endif

static f32 distance_hamming_u64(const u8 *a, const u8 *b, size_t n) {
  int same = 0;
  for (unsigned long i = 0; i < n; i++) {
    u64 va, vb;
    memcpy(&va, a + i * sizeof(u64), sizeof(u64));
    memcpy(&vb, b + i * sizeof(u64), sizeof(u64));
    same += __builtin_popcountl(va ^ vb);
  }
  return (f32)same;
}

/**
 * @brief Calculate the hamming distance between two bitvectors.
 *
 * @param a - first bitvector, MUST have d dimensions
 * @param b - second bitvector, MUST have d dimensions
 * @param d - pointer to size_t, MUST be divisible by CHAR_BIT
 * @return f32
 */
static f32 distance_hamming(const void *a, const void *b, const void *d) {
  size_t dimensions = *((size_t *)d);
  size_t n_bytes = dimensions / CHAR_BIT;

#ifdef SQLITE_VEC_ENABLE_NEON
  if (dimensions >= 128) {
    return distance_hamming_neon((const u8 *)a, (const u8 *)b, n_bytes);
  }
#endif
#ifdef SQLITE_VEC_ENABLE_AVX
  if (n_bytes >= 32 && (vec_x86_features() & VEC_X86_AVX2)) {
    return distance_hamming_avx2((const u8 *)a, (const u8 *)b, n_bytes);
  }
#endif

  if ((dimensions % 64) == 0) {
    return distance_hamming_u64((const u8 *)a, (const u8 *)b, n_bytes / sizeof(u64));
  }
  return distance_hamming_u8((u8 *)a, (u8 *)b, n_bytes);
}

/**
 * Negative inner product, so smaller = more similar like every other metric.
 * Meant for vectors whose magnitude carries meaning (MIPS); for unit vectors
 * it ranks identically to cosine without the two extra norms.
 */
static f32 dot_float(const f32 *a, const f32 *b, size_t d) {
  f32 dot = 0;
  for (size_t i = 0; i < d; i++) dot += a[i] * b[i];
  return dot;
}

#ifdef SQLITE_VEC_ENABLE_NEON
static f32 dot_float_neon(const f32 *a, const f32 *b, size_t d) {
  float32x4_t s0 = vdupq_n_f32(0), s1 = vdupq_n_f32(0);
  float32x4_t s2 = vdupq_n_f32(0), s3 = vdupq_n_f32(0);
  size_t i = 0;
  for (; i + 16 <= d; i += 16) {
    s0 = vfmaq_f32(s0, vld1q_f32(a + i), vld1q_f32(b + i));
    s1 = vfmaq_f32(s1, vld1q_f32(a + i + 4), vld1q_f32(b + i + 4));
    s2 = vfmaq_f32(s2, vld1q_f32(a + i + 8), vld1q_f32(b + i + 8));
    s3 = vfmaq_f32(s3, vld1q_f32(a + i + 12), vld1q_f32(b + i + 12));
  }
  f32 dot = vaddvq_f32(vaddq_f32(vaddq_f32(s0, s1), vaddq_f32(s2, s3)));
  for (; i < d; i++) dot += a[i] * b[i];
  return dot;
}
#endif

static f32 distance_dot_float(const void *a, const void *b, const void *d) {
  size_t dims = *((const size_t *)d);
#ifdef SQLITE_VEC_ENABLE_NEON
  if (dims >= 16) return -dot_float_neon((const f32 *)a, (const f32 *)b, dims);
#endif
  return -dot_float((const f32 *)a, (const f32 *)b, dims);
}

static f32 distance_dot_int8(const void *a, const void *b, const void *d) {
  const i8 *x = (const i8 *)a, *y = (const i8 *)b;
  size_t dims = *((const size_t *)d);
  i32 dot = 0;
  for (size_t i = 0; i < dims; i++) dot += (i32)x[i] * (i32)y[i];
  return -(f32)dot;
}

/**
 * Jaccard distance over set bits: 1 - |a AND b| / |a OR b|. 0 if both empty.
 */
static f32 distance_jaccard(const void *a, const void *b, const void *d) {
  const u8 *x = (const u8 *)a, *y = (const u8 *)b;
  size_t n_bytes = *((const size_t *)d) / CHAR_BIT;
  u32 inter = 0, uni = 0;
  for (size_t i = 0; i < n_bytes; i++) {
    inter += __builtin_popcountl((unsigned long)(x[i] & y[i]));
    uni += __builtin_popcountl((unsigned long)(x[i] | y[i]));
  }
  return uni == 0 ? 0.0f : 1.0f - (f32)inter / (f32)uni;
}

#ifdef SQLITE_VEC_TEST
f32 _test_distance_l2_sqr_float(const f32 *a, const f32 *b, size_t dims) {
  return distance_l2_sqr_float(a, b, &dims);
}
f32 _test_distance_cosine_float(const f32 *a, const f32 *b, size_t dims) {
  return distance_cosine_float(a, b, &dims);
}
f32 _test_distance_hamming(const u8 *a, const u8 *b, size_t dims) {
  return distance_hamming(a, b, &dims);
}
#endif

// from SQLite source:
// https://github.com/sqlite/sqlite/blob/a509a90958ddb234d1785ed7801880ccb18b497e/src/json.c#L153
static const char vecJsonIsSpaceX[] = {
    0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 1, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,

    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
    0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0,
};

#define vecJsonIsspace(x) (vecJsonIsSpaceX[(unsigned char)x])

typedef void (*vector_cleanup)(void *p);

void vector_cleanup_noop(void *_) { UNUSED_PARAMETER(_); }

#define JSON_SUBTYPE 74

void vtab_set_error(sqlite3_vtab *pVTab, const char *zFormat, ...) {
  va_list args;
  sqlite3_free(pVTab->zErrMsg);
  va_start(args, zFormat);
  pVTab->zErrMsg = sqlite3_vmprintf(zFormat, args);
  va_end(args);
}
struct Array {
  size_t element_size;
  size_t length;
  size_t capacity;
  void *z;
};

/**
 * @brief Initial an array with the given element size and capacity.
 *
 * @param array
 * @param element_size
 * @param init_capacity
 * @return SQLITE_OK on success, error code on failure. Only error is
 * SQLITE_NOMEM
 */
int array_init(struct Array *array, size_t element_size, size_t init_capacity) {
  int sz = element_size * init_capacity;
  void *z = sqlite3_malloc(sz);
  if (!z) {
    return SQLITE_NOMEM;
  }
  memset(z, 0, sz);

  array->element_size = element_size;
  array->length = 0;
  array->capacity = init_capacity;
  array->z = z;
  return SQLITE_OK;
}

int array_append(struct Array *array, const void *element) {
  if (array->length == array->capacity) {
    size_t new_capacity = array->capacity * 2 + 100;
    void *z = sqlite3_realloc64(array->z, array->element_size * new_capacity);
    if (z) {
      array->capacity = new_capacity;
      array->z = z;
    } else {
      return SQLITE_NOMEM;
    }
  }
  memcpy(&((unsigned char *)array->z)[array->length * array->element_size],
         element, array->element_size);
  array->length++;
  return SQLITE_OK;
}

void array_cleanup(struct Array *array) {
  if (!array)
    return;
  array->element_size = 0;
  array->length = 0;
  array->capacity = 0;
  sqlite3_free(array->z);
  array->z = NULL;
}

char *vector_subtype_name(int subtype) {
  switch (subtype) {
  case SQLITE_VEC_ELEMENT_TYPE_FLOAT32:
    return "float32";
  case SQLITE_VEC_ELEMENT_TYPE_INT8:
    return "int8";
  case SQLITE_VEC_ELEMENT_TYPE_BIT:
    return "bit";
  }
  return "";
}
char *type_name(int type) {
  switch (type) {
  case SQLITE_INTEGER:
    return "INTEGER";
  case SQLITE_BLOB:
    return "BLOB";
  case SQLITE_TEXT:
    return "TEXT";
  case SQLITE_FLOAT:
    return "FLOAT";
  case SQLITE_NULL:
    return "NULL";
  }
  return "";
}

typedef void (*fvec_cleanup)(void *vector);

void fvec_cleanup_noop(void *_) { UNUSED_PARAMETER(_); }

static int fvec_from_value(sqlite3_value *value, f32 **vector,
                           size_t *dimensions, fvec_cleanup *cleanup,
                           char **pzErr) {
  int value_type = sqlite3_value_type(value);

  if (value_type == SQLITE_BLOB) {
    const void *blob = sqlite3_value_blob(value);
    int bytes = sqlite3_value_bytes(value);
    if (bytes == 0) {
      *pzErr = sqlite3_mprintf("zero-length vectors are not supported.");
      return SQLITE_ERROR;
    }
    if ((bytes % sizeof(f32)) != 0) {
      *pzErr = sqlite3_mprintf("invalid float32 vector BLOB length. Must be "
                               "divisible by %d, found %d",
                               sizeof(f32), bytes);
      return SQLITE_ERROR;
    }
    f32 *buf = sqlite3_malloc(bytes);
    if (!buf) {
      *pzErr = sqlite3_mprintf("out of memory");
      return SQLITE_NOMEM;
    }
    memcpy(buf, blob, bytes);
    size_t n = bytes / sizeof(f32);
    for (size_t i = 0; i < n; i++) {
      if (isnan(buf[i]) || isinf(buf[i])) {
        *pzErr = sqlite3_mprintf(
            "invalid float32 vector: element %d is %s",
            (int)i, isnan(buf[i]) ? "NaN" : "Inf");
        sqlite3_free(buf);
        return SQLITE_ERROR;
      }
    }
    *vector = buf;
    *dimensions = n;
    *cleanup = sqlite3_free;
    return SQLITE_OK;
  }

  if (value_type == SQLITE_TEXT) {
    const char *source = (const char *)sqlite3_value_text(value);
    int source_len = sqlite3_value_bytes(value);
    if (source_len == 0) {
      *pzErr = sqlite3_mprintf("zero-length vectors are not supported.");
      return SQLITE_ERROR;
    }
    int i = 0;

    struct Array x;
    int rc = array_init(&x, sizeof(f32), ceil(source_len / 2.0));
    if (rc != SQLITE_OK) {
      return rc;
    }

    // advance leading whitespace to first '['
    while (i < source_len) {
      if (vecJsonIsspace(source[i])) {
        i++;
        continue;
      }
      if (source[i] == '[') {
        break;
      }

      *pzErr = sqlite3_mprintf(
          "JSON array parsing error: Input does not start with '['");
      array_cleanup(&x);
      return SQLITE_ERROR;
    }
    if (source[i] != '[') {
      *pzErr = sqlite3_mprintf(
          "JSON array parsing error: Input does not start with '['");
      array_cleanup(&x);
      return SQLITE_ERROR;
    }
    int offset = i + 1;

    while (offset < source_len) {
      char *ptr = (char *)&source[offset];
      char *endptr;

      errno = 0;
      double result = strtod_c(ptr, &endptr);
      if ((errno != 0 && result == 0) // some interval error?
          || (errno == ERANGE &&
              (result == HUGE_VAL || result == -HUGE_VAL)) // too big / smalls
      ) {
        sqlite3_free(x.z);
        *pzErr = sqlite3_mprintf("JSON parsing error");
        return SQLITE_ERROR;
      }

      if (endptr == ptr) {
        if (*ptr != ']') {
          sqlite3_free(x.z);
          *pzErr = sqlite3_mprintf("JSON parsing error");
          return SQLITE_ERROR;
        }
        goto done;
      }

      f32 res = (f32)result;
      if (isnan(res) || isinf(res)) {
        sqlite3_free(x.z);
        *pzErr = sqlite3_mprintf(
            "invalid float32 vector: element %d is %s",
            (int)x.length, isnan(res) ? "NaN" : "Inf");
        return SQLITE_ERROR;
      }
      array_append(&x, (const void *)&res);

      offset += (endptr - ptr);
      while (offset < source_len) {
        if (vecJsonIsspace(source[offset])) {
          offset++;
          continue;
        }
        if (source[offset] == ',') {
          offset++;
          continue;
        }
        if (source[offset] == ']')
          goto done;
        break;
      }
    }

  done:

    if (x.length > 0) {
      *vector = (f32 *)x.z;
      *dimensions = x.length;
      *cleanup = sqlite3_free;
      return SQLITE_OK;
    }
    sqlite3_free(x.z);
    *pzErr = sqlite3_mprintf("zero-length vectors are not supported.");
    return SQLITE_ERROR;
  }

  *pzErr = sqlite3_mprintf(
      "Input must have type BLOB (compact format) or TEXT (JSON), found %s",
      type_name(value_type));
  return SQLITE_ERROR;
}

static int bitvec_from_value(sqlite3_value *value, u8 **vector,
                             size_t *dimensions, vector_cleanup *cleanup,
                             char **pzErr) {
  int value_type = sqlite3_value_type(value);
  if (value_type == SQLITE_BLOB) {
    const void *blob = sqlite3_value_blob(value);
    int bytes = sqlite3_value_bytes(value);
    if (bytes == 0) {
      *pzErr = sqlite3_mprintf("zero-length vectors are not supported.");
      return SQLITE_ERROR;
    }
    *vector = (u8 *)blob;
    *dimensions = bytes * CHAR_BIT;
    *cleanup = vector_cleanup_noop;
    return SQLITE_OK;
  }
  *pzErr = sqlite3_mprintf("Unknown type for bitvector.");
  return SQLITE_ERROR;
}

static int int8_vec_from_value(sqlite3_value *value, i8 **vector,
                               size_t *dimensions, vector_cleanup *cleanup,
                               char **pzErr) {
  int value_type = sqlite3_value_type(value);
  if (value_type == SQLITE_BLOB) {
    const void *blob = sqlite3_value_blob(value);
    int bytes = sqlite3_value_bytes(value);
    if (bytes == 0) {
      *pzErr = sqlite3_mprintf("zero-length vectors are not supported.");
      return SQLITE_ERROR;
    }
    *vector = (i8 *)blob;
    *dimensions = bytes;
    *cleanup = vector_cleanup_noop;
    return SQLITE_OK;
  }

  if (value_type == SQLITE_TEXT) {
    const char *source = (const char *)sqlite3_value_text(value);
    int source_len = sqlite3_value_bytes(value);
    int i = 0;

    if (source_len == 0) {
      *pzErr = sqlite3_mprintf("zero-length vectors are not supported.");
      return SQLITE_ERROR;
    }

    struct Array x;
    int rc = array_init(&x, sizeof(i8), ceil(source_len / 2.0));
    if (rc != SQLITE_OK) {
      return rc;
    }

    // advance leading whitespace to first '['
    while (i < source_len) {
      if (vecJsonIsspace(source[i])) {
        i++;
        continue;
      }
      if (source[i] == '[') {
        break;
      }

      *pzErr = sqlite3_mprintf(
          "JSON array parsing error: Input does not start with '['");
      array_cleanup(&x);
      return SQLITE_ERROR;
    }
    if (source[i] != '[') {
      *pzErr = sqlite3_mprintf(
          "JSON array parsing error: Input does not start with '['");
      array_cleanup(&x);
      return SQLITE_ERROR;
    }
    int offset = i + 1;

    while (offset < source_len) {
      char *ptr = (char *)&source[offset];
      char *endptr;

      errno = 0;
      long result = strtol(ptr, &endptr, 10);
      if ((errno != 0 && result == 0) ||
          (errno == ERANGE && (result == LONG_MAX || result == LONG_MIN))) {
        sqlite3_free(x.z);
        *pzErr = sqlite3_mprintf("JSON parsing error");
        return SQLITE_ERROR;
      }

      if (endptr == ptr) {
        if (*ptr != ']') {
          sqlite3_free(x.z);
          *pzErr = sqlite3_mprintf("JSON parsing error");
          return SQLITE_ERROR;
        }
        goto done;
      }

      if (result < INT8_MIN || result > INT8_MAX) {
        sqlite3_free(x.z);
        *pzErr =
            sqlite3_mprintf("JSON parsing error: value out of range for int8");
        return SQLITE_ERROR;
      }

      i8 res = (i8)result;
      array_append(&x, (const void *)&res);

      offset += (endptr - ptr);
      while (offset < source_len) {
        if (vecJsonIsspace(source[offset])) {
          offset++;
          continue;
        }
        if (source[offset] == ',') {
          offset++;
          continue;
        }
        if (source[offset] == ']')
          goto done;
        break;
      }
    }

  done:

    if (x.length > 0) {
      *vector = (i8 *)x.z;
      *dimensions = x.length;
      *cleanup = (vector_cleanup)sqlite3_free;
      return SQLITE_OK;
    }
    sqlite3_free(x.z);
    *pzErr = sqlite3_mprintf("zero-length vectors are not supported.");
    return SQLITE_ERROR;
  }

  *pzErr = sqlite3_mprintf("Unknown type for int8 vector.");
  return SQLITE_ERROR;
}

/**
 * @brief Extract a vector from a sqlite3_value. Can be a float32, int8, or bit
 * vector.
 *
 * @param value: the sqlite3_value to read from.
 * @param vector: Output pointer to vector data.
 * @param dimensions: Output number of dimensions
 * @param dimensions: Output vector element type
 * @param cleanup
 * @param pzErrorMessage
 * @return int SQLITE_OK on success, error code otherwise
 */
int vector_from_value(sqlite3_value *value, void **vector, size_t *dimensions,
                      enum VectorElementType *element_type,
                      vector_cleanup *cleanup, char **pzErrorMessage) {
  int subtype = sqlite3_value_subtype(value);
  if (!subtype || (subtype == SQLITE_VEC_ELEMENT_TYPE_FLOAT32) ||
      (subtype == JSON_SUBTYPE)) {
    int rc = fvec_from_value(value, (f32 **)vector, dimensions,
                             (fvec_cleanup *)cleanup, pzErrorMessage);
    if (rc == SQLITE_OK) {
      *element_type = SQLITE_VEC_ELEMENT_TYPE_FLOAT32;
    }
    return rc;
  }

  if (subtype == SQLITE_VEC_ELEMENT_TYPE_BIT) {
    int rc = bitvec_from_value(value, (u8 **)vector, dimensions, cleanup,
                               pzErrorMessage);
    if (rc == SQLITE_OK) {
      *element_type = SQLITE_VEC_ELEMENT_TYPE_BIT;
    }
    return rc;
  }
  if (subtype == SQLITE_VEC_ELEMENT_TYPE_INT8) {
    int rc = int8_vec_from_value(value, (i8 **)vector, dimensions, cleanup,
                                 pzErrorMessage);
    if (rc == SQLITE_OK) {
      *element_type = SQLITE_VEC_ELEMENT_TYPE_INT8;
    }
    return rc;
  }
  *pzErrorMessage = sqlite3_mprintf("Unknown subtype: %d", subtype);
  return SQLITE_ERROR;
}

int ensure_vector_match(sqlite3_value *aValue, sqlite3_value *bValue, void **a,
                        void **b, enum VectorElementType *element_type,
                        size_t *dimensions, vector_cleanup *outACleanup,
                        vector_cleanup *outBCleanup, char **outError) {
  int rc;
  enum VectorElementType aType, bType;
  size_t aDims, bDims;
  char *error = NULL;
  vector_cleanup aCleanup, bCleanup;

  rc = vector_from_value(aValue, a, &aDims, &aType, &aCleanup, &error);
  if (rc != SQLITE_OK) {
    *outError = sqlite3_mprintf("Error reading 1st vector: %s", error);
    sqlite3_free(error);
    return SQLITE_ERROR;
  }

  rc = vector_from_value(bValue, b, &bDims, &bType, &bCleanup, &error);
  if (rc != SQLITE_OK) {
    *outError = sqlite3_mprintf("Error reading 2nd vector: %s", error);
    sqlite3_free(error);
    aCleanup(*a);
    return SQLITE_ERROR;
  }

  if (aType != bType) {
    *outError =
        sqlite3_mprintf("Vector type mistmatch. First vector has type %s, "
                        "while the second has type %s.",
                        vector_subtype_name(aType), vector_subtype_name(bType));
    aCleanup(*a);
    bCleanup(*b);
    return SQLITE_ERROR;
  }
  if (aDims != bDims) {
    *outError = sqlite3_mprintf(
        "Vector dimension mistmatch. First vector has %ld dimensions, "
        "while the second has %ld dimensions.",
        aDims, bDims);
    aCleanup(*a);
    bCleanup(*b);
    return SQLITE_ERROR;
  }
  *element_type = aType;
  *dimensions = aDims;
  *outACleanup = aCleanup;
  *outBCleanup = bCleanup;
  return SQLITE_OK;
}

int _cmp(const void *a, const void *b) {
  i64 x = *(const i64 *)a;
  i64 y = *(const i64 *)b;
  return (x > y) - (x < y);
}

// Filtered KNN, one policy for every index: a `rowid in (...)` filter of at
// most VEC0_KNN_EXACT_FILTER_MAX rows ranks each named row by its exact
// distance, since a selective filter starves an index search of matches; a
// larger one is applied while the index is searched. rowidsIn is
// sorted (vec0_rowids_in_collect), and NULL means no filter.
#define VEC0_KNN_EXACT_FILTER_MAX 4096

static int vec0_rowids_rank_exact(const struct Array *rowidsIn) {
  return rowidsIn && rowidsIn->length <= VEC0_KNN_EXACT_FILTER_MAX;
}

static int vec0_rowids_contains(const struct Array *rowidsIn, i64 rowid) {
  return !rowidsIn ||
         bsearch(&rowid, rowidsIn->z, rowidsIn->length, sizeof(i64), _cmp) != NULL;
}

#pragma region scalar functions
static void vec_f32(sqlite3_context *context, int argc, sqlite3_value **argv) {
  assert(argc == 1);
  int rc;
  f32 *vector = NULL;
  size_t dimensions;
  fvec_cleanup cleanup;
  char *errmsg;
  rc = fvec_from_value(argv[0], &vector, &dimensions, &cleanup, &errmsg);
  if (rc != SQLITE_OK) {
    sqlite3_result_error(context, errmsg, -1);
    sqlite3_free(errmsg);
    return;
  }
  sqlite3_result_blob(context, vector, dimensions * sizeof(f32),
                      (void (*)(void *))cleanup);
  sqlite3_result_subtype(context, SQLITE_VEC_ELEMENT_TYPE_FLOAT32);
}

static void vec_bit(sqlite3_context *context, int argc, sqlite3_value **argv) {
  assert(argc == 1);
  int rc;
  u8 *vector;
  size_t dimensions;
  vector_cleanup cleanup;
  char *errmsg;
  rc = bitvec_from_value(argv[0], &vector, &dimensions, &cleanup, &errmsg);
  if (rc != SQLITE_OK) {
    sqlite3_result_error(context, errmsg, -1);
    sqlite3_free(errmsg);
    return;
  }
  sqlite3_result_blob(context, vector, dimensions / CHAR_BIT, SQLITE_TRANSIENT);
  sqlite3_result_subtype(context, SQLITE_VEC_ELEMENT_TYPE_BIT);
  cleanup(vector);
}
static void vec_int8(sqlite3_context *context, int argc, sqlite3_value **argv) {
  assert(argc == 1);
  int rc;
  i8 *vector;
  size_t dimensions;
  vector_cleanup cleanup;
  char *errmsg;
  rc = int8_vec_from_value(argv[0], &vector, &dimensions, &cleanup, &errmsg);
  if (rc != SQLITE_OK) {
    sqlite3_result_error(context, errmsg, -1);
    sqlite3_free(errmsg);
    return;
  }
  sqlite3_result_blob(context, vector, dimensions, SQLITE_TRANSIENT);
  sqlite3_result_subtype(context, SQLITE_VEC_ELEMENT_TYPE_INT8);
  cleanup(vector);
}

static void vec_length(sqlite3_context *context, int argc,
                       sqlite3_value **argv) {
  assert(argc == 1);
  int rc;
  void *vector;
  size_t dimensions;
  vector_cleanup cleanup;
  char *errmsg;
  enum VectorElementType elementType;
  rc = vector_from_value(argv[0], &vector, &dimensions, &elementType, &cleanup,
                         &errmsg);
  if (rc != SQLITE_OK) {
    sqlite3_result_error(context, errmsg, -1);
    sqlite3_free(errmsg);
    return;
  }
  sqlite3_result_int64(context, dimensions);
  cleanup(vector);
}

typedef struct {
  void *a;
  void *b;
  size_t dimensions;
  enum VectorElementType elementType;
  vector_cleanup aCleanup;
  vector_cleanup bCleanup;
} VecMatchedPair;

static int vec_match_pair_or_error(sqlite3_context *context, int argc,
                                   sqlite3_value **argv, VecMatchedPair *out) {
  assert(argc == 2);
  char *error = NULL;
  out->a = NULL;
  out->b = NULL;
  int rc = ensure_vector_match(argv[0], argv[1], &out->a, &out->b,
                               &out->elementType, &out->dimensions,
                               &out->aCleanup, &out->bCleanup, &error);
  if (rc != SQLITE_OK) {
    sqlite3_result_error(context, error, -1);
    sqlite3_free(error);
  }
  return rc;
}

static void vec_matched_pair_free(VecMatchedPair *p) {
  p->aCleanup(p->a);
  p->bCleanup(p->b);
}

static void vec_distance_float_or_int8(
    sqlite3_context *context, int argc, sqlite3_value **argv,
    f32 (*fn_f32)(const void *, const void *, const void *),
    f32 (*fn_i8)(const void *, const void *, const void *),
    const char *bit_err) {
  VecMatchedPair p;
  if (vec_match_pair_or_error(context, argc, argv, &p) != SQLITE_OK) {
    return;
  }
  if (p.elementType == SQLITE_VEC_ELEMENT_TYPE_FLOAT32) {
    sqlite3_result_double(context, fn_f32(p.a, p.b, &p.dimensions));
  } else if (p.elementType == SQLITE_VEC_ELEMENT_TYPE_INT8) {
    sqlite3_result_double(context, fn_i8(p.a, p.b, &p.dimensions));
  } else {
    sqlite3_result_error(context, bit_err, -1);
  }
  vec_matched_pair_free(&p);
}

static void vec_distance_cosine(sqlite3_context *context, int argc,
                                sqlite3_value **argv) {
  vec_distance_float_or_int8(
      context, argc, argv, distance_cosine_float, distance_cosine_int8,
      "Cannot calculate cosine distance between two bitvectors.");
}

static void vec_distance_l2(sqlite3_context *context, int argc,
                            sqlite3_value **argv) {
  VecMatchedPair p;
  if (vec_match_pair_or_error(context, argc, argv, &p) != SQLITE_OK) {
    return;
  }
  if (p.elementType == SQLITE_VEC_ELEMENT_TYPE_FLOAT32) {
    sqlite3_result_double(context, l2_float_wide(p.a, p.b, p.dimensions));
  } else if (p.elementType == SQLITE_VEC_ELEMENT_TYPE_INT8) {
    sqlite3_result_double(context, distance_l2_sqr_int8(p.a, p.b, &p.dimensions));
  } else {
    sqlite3_result_error(context, "Cannot calculate L2 distance between two bitvectors.", -1);
  }
  vec_matched_pair_free(&p);
}

static void vec_distance_l1(sqlite3_context *context, int argc,
                            sqlite3_value **argv) {
  VecMatchedPair p;
  if (vec_match_pair_or_error(context, argc, argv, &p) != SQLITE_OK) {
    return;
  }
  switch (p.elementType) {
  case SQLITE_VEC_ELEMENT_TYPE_BIT:
    sqlite3_result_error(
        context, "Cannot calculate L1 distance between two bitvectors.", -1);
    break;
  case SQLITE_VEC_ELEMENT_TYPE_FLOAT32:
    sqlite3_result_double(context, distance_l1_f32(p.a, p.b, &p.dimensions));
    break;
  case SQLITE_VEC_ELEMENT_TYPE_INT8:
    sqlite3_result_int(context, distance_l1_int8(p.a, p.b, &p.dimensions));
    break;
  }
  vec_matched_pair_free(&p);
}

static void vec_distance_hamming(sqlite3_context *context, int argc,
                                 sqlite3_value **argv) {
  VecMatchedPair p;
  if (vec_match_pair_or_error(context, argc, argv, &p) != SQLITE_OK) {
    return;
  }
  if (p.elementType == SQLITE_VEC_ELEMENT_TYPE_BIT) {
    sqlite3_result_double(context, distance_hamming(p.a, p.b, &p.dimensions));
  } else {
    const char *msg =
        (p.elementType == SQLITE_VEC_ELEMENT_TYPE_FLOAT32)
            ? "Cannot calculate hamming distance between two float32 vectors."
            : "Cannot calculate hamming distance between two int8 vectors.";
    sqlite3_result_error(context, msg, -1);
  }
  vec_matched_pair_free(&p);
}

static void vec_distance_dot(sqlite3_context *context, int argc,
                             sqlite3_value **argv) {
  assert(argc == 2);
  void *a = NULL, *b = NULL;
  size_t dimensions;
  vector_cleanup aCleanup, bCleanup;
  char *error;
  enum VectorElementType elementType;
  int rc = ensure_vector_match(argv[0], argv[1], &a, &b, &elementType,
                               &dimensions, &aCleanup, &bCleanup, &error);
  if (rc != SQLITE_OK) {
    sqlite3_result_error(context, error, -1);
    sqlite3_free(error);
    return;
  }
  switch (elementType) {
  case SQLITE_VEC_ELEMENT_TYPE_BIT:
    sqlite3_result_error(
        context, "Cannot calculate dot distance between two bitvectors.", -1);
    break;
  case SQLITE_VEC_ELEMENT_TYPE_FLOAT32:
    sqlite3_result_double(context, distance_dot_float(a, b, &dimensions));
    break;
  case SQLITE_VEC_ELEMENT_TYPE_INT8:
    sqlite3_result_double(context, distance_dot_int8(a, b, &dimensions));
    break;
  }
  aCleanup(a);
  bCleanup(b);
}

static void vec_distance_jaccard(sqlite3_context *context, int argc,
                                 sqlite3_value **argv) {
  assert(argc == 2);
  void *a = NULL, *b = NULL;
  size_t dimensions;
  vector_cleanup aCleanup, bCleanup;
  char *error;
  enum VectorElementType elementType;
  int rc = ensure_vector_match(argv[0], argv[1], &a, &b, &elementType,
                               &dimensions, &aCleanup, &bCleanup, &error);
  if (rc != SQLITE_OK) {
    sqlite3_result_error(context, error, -1);
    sqlite3_free(error);
    return;
  }
  if (elementType == SQLITE_VEC_ELEMENT_TYPE_BIT) {
    sqlite3_result_double(context, distance_jaccard(a, b, &dimensions));
  } else {
    sqlite3_result_error(
        context, "Jaccard distance is only defined for bitvectors.", -1);
  }
  aCleanup(a);
  bCleanup(b);
}

size_t vector_byte_size(enum VectorElementType elementType,
                               size_t dimensions);

static void vec_concat(sqlite3_context *context, int argc,
                       sqlite3_value **argv) {
  assert(argc == 2);
  void *a = NULL, *b = NULL;
  size_t aDims, bDims;
  vector_cleanup aCleanup, bCleanup;
  char *error;
  enum VectorElementType aType, bType;
  if (vector_from_value(argv[0], &a, &aDims, &aType, &aCleanup, &error) !=
      SQLITE_OK) {
    sqlite3_result_error(context, error, -1);
    sqlite3_free(error);
    return;
  }
  if (vector_from_value(argv[1], &b, &bDims, &bType, &bCleanup, &error) !=
      SQLITE_OK) {
    sqlite3_result_error(context, error, -1);
    sqlite3_free(error);
    aCleanup(a);
    return;
  }
  if (aType != bType) {
    sqlite3_result_error(context,
                         "Cannot concatenate vectors of different types.", -1);
    goto finish;
  }
  size_t aBytes = vector_byte_size(aType, aDims);
  size_t bBytes = vector_byte_size(bType, bDims);
  u8 *out = sqlite3_malloc64(aBytes + bBytes);
  if (!out) {
    sqlite3_result_error_nomem(context);
    goto finish;
  }
  memcpy(out, a, aBytes);
  memcpy(out + aBytes, b, bBytes);
  sqlite3_result_blob64(context, out, aBytes + bBytes, sqlite3_free);
  sqlite3_result_subtype(context, aType);
finish:
  aCleanup(a);
  bCleanup(b);
}

char *vec_type_name(enum VectorElementType elementType) {
  switch (elementType) {
  case SQLITE_VEC_ELEMENT_TYPE_FLOAT32:
    return "float32";
  case SQLITE_VEC_ELEMENT_TYPE_INT8:
    return "int8";
  case SQLITE_VEC_ELEMENT_TYPE_BIT:
    return "bit";
  }
  return "";
}

static void vec_type(sqlite3_context *context, int argc, sqlite3_value **argv) {
  assert(argc == 1);
  void *vector;
  size_t dimensions;
  vector_cleanup cleanup;
  char *pzError;
  enum VectorElementType elementType;
  int rc = vector_from_value(argv[0], &vector, &dimensions, &elementType,
                             &cleanup, &pzError);
  if (rc != SQLITE_OK) {
    sqlite3_result_error(context, pzError, -1);
    sqlite3_free(pzError);
    return;
  }
  sqlite3_result_text(context, vec_type_name(elementType), -1, SQLITE_STATIC);
  cleanup(vector);
}
/**
 * Sign-bit quantization shared by the IVF and DiskANN binary quantizers and
 * vec_quantize_binary(): bit i is set when src[i] > 0. (The rescore bit
 * quantizer sets it for src[i] >= 0; its stored format keeps that rule.)
 */
static void vec0_quantize_binary_f32(const f32 *src, u8 *dst, size_t n) {
  memset(dst, 0, n / CHAR_BIT);
  for (size_t i = 0; i < n; i++) {
    if (src[i] > 0.0f) dst[i / CHAR_BIT] |= (u8)(1 << (i % CHAR_BIT));
  }
}

/**
 * Map [-1, 1] onto int8 [-128, 127], clamping outside values (and NaN) so the
 * float -> int8 conversion is always defined. Shared by the rescore and
 * DiskANN int8 quantizers.
 */
static void vec0_quantize_int8_unit(const f32 *src, i8 *dst, size_t n) {
  const f32 step = 2.0f / 255.0f;
  for (size_t i = 0; i < n; i++) {
    f32 v = (src[i] + 1.0f) / step - 128.0f;
    if (!(v <= 127.0f)) v = 127.0f;
    if (!(v >= -128.0f)) v = -128.0f;
    dst[i] = (i8)v;
  }
}

static void vec_quantize_binary(sqlite3_context *context, int argc,
                                sqlite3_value **argv) {
  assert(argc == 1);
  void *vector;
  size_t dimensions;
  vector_cleanup vectorCleanup;
  char *pzError;
  enum VectorElementType elementType;
  int rc = vector_from_value(argv[0], &vector, &dimensions, &elementType,
                             &vectorCleanup, &pzError);
  if (rc != SQLITE_OK) {
    sqlite3_result_error(context, pzError, -1);
    sqlite3_free(pzError);
    return;
  }

  if (dimensions <= 0) {
    sqlite3_result_error(context, "Zero length vectors are not supported.", -1);
    goto cleanup;
    return;
  }
  if ((dimensions % CHAR_BIT) != 0) {
    sqlite3_result_error(
        context,
        "Binary quantization requires vectors with a length divisible by 8",
        -1);
    goto cleanup;
    return;
  }

  int sz = dimensions / CHAR_BIT;
  u8 *out = sqlite3_malloc(sz);
  if (!out) {
    sqlite3_result_error_code(context, SQLITE_NOMEM);
    goto cleanup;
    return;
  }
  memset(out, 0, sz);

  switch (elementType) {
  case SQLITE_VEC_ELEMENT_TYPE_FLOAT32: {
    vec0_quantize_binary_f32((const f32 *)vector, out, dimensions);
    break;
  }
  case SQLITE_VEC_ELEMENT_TYPE_INT8: {
    for (size_t i = 0; i < dimensions; i++) {
      int res = ((i8 *)vector)[i] > 0;
      out[i / 8] |= (res << (i % 8));
    }
    break;
  }
  case SQLITE_VEC_ELEMENT_TYPE_BIT: {
    sqlite3_result_error(context,
                         "Can only binary quantize float or int8 vectors", -1);
    sqlite3_free(out);
    return;
  }
  }
  sqlite3_result_blob(context, out, sz, sqlite3_free);
  sqlite3_result_subtype(context, SQLITE_VEC_ELEMENT_TYPE_BIT);

cleanup:
  vectorCleanup(vector);
}

static void vec_quantize_int8(sqlite3_context *context, int argc,
                              sqlite3_value **argv) {
  assert(argc == 2);
  f32 *srcVector;
  size_t dimensions;
  fvec_cleanup srcCleanup;
  char *err;
  i8 *out = NULL;
  int rc = fvec_from_value(argv[0], &srcVector, &dimensions, &srcCleanup, &err);
  if (rc != SQLITE_OK) {
    sqlite3_result_error(context, err, -1);
    sqlite3_free(err);
    return;
  }

  int sz = dimensions * sizeof(i8);
  out = sqlite3_malloc(sz);
  if (!out) {
    sqlite3_result_error_nomem(context);
    goto cleanup;
  }
  memset(out, 0, sz);

  if ((sqlite3_value_type(argv[1]) != SQLITE_TEXT) ||
      (sqlite3_value_bytes(argv[1]) != strlen("unit")) ||
      (sqlite3_stricmp((const char *)sqlite3_value_text(argv[1]), "unit") !=
       0)) {
    sqlite3_result_error(
        context, "2nd argument to vec_quantize_int8() must be 'unit'.", -1);
    sqlite3_free(out);
    goto cleanup;
  }
  f32 step = (1.0 - (-1.0)) / 255;
  for (size_t i = 0; i < dimensions; i++) {
    double val = ((srcVector[i] - (-1.0)) / step) - 128;
    if (!(val <= 127.0)) val = 127.0;   /* also clamps NaN */
    if (!(val >= -128.0)) val = -128.0;
    out[i] = (i8)val;
  }

  sqlite3_result_blob(context, out, dimensions * sizeof(i8), sqlite3_free);
  sqlite3_result_subtype(context, SQLITE_VEC_ELEMENT_TYPE_INT8);

cleanup:
  srcCleanup(srcVector);
}

static void vec_add_sub_impl(sqlite3_context *context, int argc,
                             sqlite3_value **argv, int subtract) {
  VecMatchedPair p;
  if (vec_match_pair_or_error(context, argc, argv, &p) != SQLITE_OK) {
    return;
  }

  switch (p.elementType) {
  case SQLITE_VEC_ELEMENT_TYPE_BIT:
    sqlite3_result_error(context,
                         subtract ? "Cannot subtract two bitvectors together."
                                  : "Cannot add two bitvectors together.",
                         -1);
    break;
  case SQLITE_VEC_ELEMENT_TYPE_FLOAT32: {
    size_t outSize = p.dimensions * sizeof(f32);
    f32 *out = sqlite3_malloc(outSize);
    if (!out) {
      sqlite3_result_error_nomem(context);
      break;
    }
    const f32 *fa = (const f32 *)p.a;
    const f32 *fb = (const f32 *)p.b;
    for (size_t i = 0; i < p.dimensions; i++) {
      out[i] = subtract ? (fa[i] - fb[i]) : (fa[i] + fb[i]);
    }
    sqlite3_result_blob(context, out, outSize, sqlite3_free);
    sqlite3_result_subtype(context, SQLITE_VEC_ELEMENT_TYPE_FLOAT32);
    break;
  }
  case SQLITE_VEC_ELEMENT_TYPE_INT8: {
    size_t outSize = p.dimensions * sizeof(i8);
    i8 *out = sqlite3_malloc(outSize);
    if (!out) {
      sqlite3_result_error_nomem(context);
      break;
    }
    const i8 *ia = (const i8 *)p.a;
    const i8 *ib = (const i8 *)p.b;
    for (size_t i = 0; i < p.dimensions; i++) {
      out[i] = subtract ? (i8)(ia[i] - ib[i]) : (i8)(ia[i] + ib[i]);
    }
    sqlite3_result_blob(context, out, outSize, sqlite3_free);
    sqlite3_result_subtype(context, SQLITE_VEC_ELEMENT_TYPE_INT8);
    break;
  }
  }
  vec_matched_pair_free(&p);
}

static void vec_add(sqlite3_context *context, int argc, sqlite3_value **argv) {
  vec_add_sub_impl(context, argc, argv, 0);
}
static void vec_sub(sqlite3_context *context, int argc, sqlite3_value **argv) {
  vec_add_sub_impl(context, argc, argv, 1);
}
static void vec_slice(sqlite3_context *context, int argc,
                      sqlite3_value **argv) {
  assert(argc == 3);

  void *vector;
  size_t dimensions;
  vector_cleanup cleanup;
  char *err;
  enum VectorElementType elementType;

  int rc = vector_from_value(argv[0], &vector, &dimensions, &elementType,
                             &cleanup, &err);
  if (rc != SQLITE_OK) {
    sqlite3_result_error(context, err, -1);
    sqlite3_free(err);
    return;
  }

  int start = sqlite3_value_int(argv[1]);
  int end = sqlite3_value_int(argv[2]);

  if (start < 0) {
    sqlite3_result_error(context,
                         "slice 'start' index must be a postive number.", -1);
    goto done;
  }
  if (end < 0) {
    sqlite3_result_error(context, "slice 'end' index must be a postive number.",
                         -1);
    goto done;
  }
  if (((size_t)start) > dimensions) {
    sqlite3_result_error(
        context, "slice 'start' index is greater than the number of dimensions",
        -1);
    goto done;
  }
  if (((size_t)end) > dimensions) {
    sqlite3_result_error(
        context, "slice 'end' index is greater than the number of dimensions",
        -1);
    goto done;
  }
  if (start > end) {
    sqlite3_result_error(context,
                         "slice 'start' index is greater than 'end' index", -1);
    goto done;
  }
  if (start == end) {
    sqlite3_result_error(context,
                         "slice 'start' index is equal to the 'end' index, "
                         "vectors must have non-zero length",
                         -1);
    goto done;
  }
  size_t n = end - start;

  switch (elementType) {
  case SQLITE_VEC_ELEMENT_TYPE_FLOAT32: {
    int outSize = n * sizeof(f32);
    f32 *out = sqlite3_malloc(outSize);
    if (!out) {
      sqlite3_result_error_nomem(context);
      goto done;
    }
    memset(out, 0, outSize);
    for (size_t i = 0; i < n; i++) {
      out[i] = ((f32 *)vector)[start + i];
    }
    sqlite3_result_blob(context, out, outSize, sqlite3_free);
    sqlite3_result_subtype(context, SQLITE_VEC_ELEMENT_TYPE_FLOAT32);
    goto done;
  }
  case SQLITE_VEC_ELEMENT_TYPE_INT8: {
    int outSize = n * sizeof(i8);
    i8 *out = sqlite3_malloc(outSize);
    if (!out) {
      sqlite3_result_error_nomem(context);
      return;
    }
    memset(out, 0, outSize);
    for (size_t i = 0; i < n; i++) {
      out[i] = ((i8 *)vector)[start + i];
    }
    sqlite3_result_blob(context, out, outSize, sqlite3_free);
    sqlite3_result_subtype(context, SQLITE_VEC_ELEMENT_TYPE_INT8);
    goto done;
  }
  case SQLITE_VEC_ELEMENT_TYPE_BIT: {
    if ((start % CHAR_BIT) != 0) {
      sqlite3_result_error(context, "start index must be divisible by 8.", -1);
      goto done;
    }
    if ((end % CHAR_BIT) != 0) {
      sqlite3_result_error(context, "end index must be divisible by 8.", -1);
      goto done;
    }
    int outSize = n / CHAR_BIT;
    u8 *out = sqlite3_malloc(outSize);
    if (!out) {
      sqlite3_result_error_nomem(context);
      return;
    }
    memset(out, 0, outSize);
    for (size_t i = 0; i < n / CHAR_BIT; i++) {
      out[i] = ((u8 *)vector)[(start / CHAR_BIT) + i];
    }
    sqlite3_result_blob(context, out, outSize, sqlite3_free);
    sqlite3_result_subtype(context, SQLITE_VEC_ELEMENT_TYPE_BIT);
    goto done;
  }
  }
done:
  cleanup(vector);
}

static void vec_to_json(sqlite3_context *context, int argc,
                        sqlite3_value **argv) {
  assert(argc == 1);
  void *vector;
  size_t dimensions;
  vector_cleanup cleanup;
  char *err;
  enum VectorElementType elementType;

  int rc = vector_from_value(argv[0], &vector, &dimensions, &elementType,
                             &cleanup, &err);
  if (rc != SQLITE_OK) {
    sqlite3_result_error(context, err, -1);
    sqlite3_free(err);
    return;
  }

  sqlite3_str *str = sqlite3_str_new(sqlite3_context_db_handle(context));
  sqlite3_str_appendall(str, "[");
  for (size_t i = 0; i < dimensions; i++) {
    if (i != 0) {
      sqlite3_str_appendall(str, ",");
    }
    if (elementType == SQLITE_VEC_ELEMENT_TYPE_FLOAT32) {
      f32 value = ((f32 *)vector)[i];
      if (isnan(value)) {
        sqlite3_str_appendall(str, "null");
      } else {
        sqlite3_str_appendf(str, "%f", value);
      }

    } else if (elementType == SQLITE_VEC_ELEMENT_TYPE_INT8) {
      sqlite3_str_appendf(str, "%d", ((i8 *)vector)[i]);
    } else if (elementType == SQLITE_VEC_ELEMENT_TYPE_BIT) {
      u8 b = (((u8 *)vector)[i / 8] >> (i % CHAR_BIT)) & 1;
      sqlite3_str_appendf(str, "%d", b);
    }
  }
  sqlite3_str_appendall(str, "]");
  int len = sqlite3_str_length(str);
  char *s = sqlite3_str_finish(str);
  if (s) {
    sqlite3_result_text(context, s, len, sqlite3_free);
    sqlite3_result_subtype(context, JSON_SUBTYPE);
  } else {
    sqlite3_result_error_nomem(context);
  }
  cleanup(vector);
}

static void vec_normalize(sqlite3_context *context, int argc,
                          sqlite3_value **argv) {
  assert(argc == 1);
  void *vector;
  size_t dimensions;
  vector_cleanup cleanup;
  char *err;
  enum VectorElementType elementType;

  int rc = vector_from_value(argv[0], &vector, &dimensions, &elementType,
                             &cleanup, &err);
  if (rc != SQLITE_OK) {
    sqlite3_result_error(context, err, -1);
    sqlite3_free(err);
    return;
  }

  if (elementType != SQLITE_VEC_ELEMENT_TYPE_FLOAT32) {
    sqlite3_result_error(
        context, "only float32 vectors are supported when normalizing", -1);
    cleanup(vector);
    return;
  }

  int outSize = dimensions * sizeof(f32);
  f32 *out = sqlite3_malloc(outSize);
  if (!out) {
    cleanup(vector);
    sqlite3_result_error_code(context, SQLITE_NOMEM);
    return;
  }
  memset(out, 0, outSize);

  f32 *v = (f32 *)vector;

  // Accumulate in double so that squaring small or large f32 elements does
  // not underflow or overflow, see distance_cosine_float().
  double norm = 0;
  for (size_t i = 0; i < dimensions; i++) {
    norm += (double)v[i] * (double)v[i];
  }
  norm = sqrt(norm);
  for (size_t i = 0; i < dimensions; i++) {
    out[i] = v[i] / norm;
  }

  sqlite3_result_blob(context, out, dimensions * sizeof(f32), sqlite3_free);
  sqlite3_result_subtype(context, SQLITE_VEC_ELEMENT_TYPE_FLOAT32);
  cleanup(vector);
}

static void _static_text_func(sqlite3_context *context, int argc,
                              sqlite3_value **argv) {
  UNUSED_PARAMETER(argc);
  UNUSED_PARAMETER(argv);
  sqlite3_result_text(context, sqlite3_user_data(context), -1, SQLITE_STATIC);
}

#pragma endregion

enum Vec0TokenType {
  TOKEN_TYPE_IDENTIFIER,
  TOKEN_TYPE_DIGIT,
  TOKEN_TYPE_LBRACKET,
  TOKEN_TYPE_RBRACKET,
  TOKEN_TYPE_PLUS,
  TOKEN_TYPE_EQ,
  TOKEN_TYPE_LPAREN,
  TOKEN_TYPE_RPAREN,
  TOKEN_TYPE_COMMA,
};
struct Vec0Token {
  enum Vec0TokenType token_type;
  char *start;
  char *end;
};

int is_alpha(char x) {
  return (x >= 'a' && x <= 'z') || (x >= 'A' && x <= 'Z');
}
int is_digit(char x) { return (x >= '0' && x <= '9'); }
int is_whitespace(char x) {
  return x == ' ' || x == '\t' || x == '\n' || x == '\r';
}

#define VEC0_TOKEN_RESULT_EOF 1
#define VEC0_TOKEN_RESULT_SOME 2
#define VEC0_TOKEN_RESULT_ERROR 3

int vec0_token_next(char *start, char *end, struct Vec0Token *out) {
  char *ptr = start;
  while (ptr < end) {
    char curr = *ptr;
    if (is_whitespace(curr)) {
      ptr++;
      continue;
    } else if (curr == '+') {
      ptr++;
      out->start = ptr;
      out->end = ptr;
      out->token_type = TOKEN_TYPE_PLUS;
      return VEC0_TOKEN_RESULT_SOME;
    } else if (curr == '[') {
      ptr++;
      out->start = ptr;
      out->end = ptr;
      out->token_type = TOKEN_TYPE_LBRACKET;
      return VEC0_TOKEN_RESULT_SOME;
    } else if (curr == ']') {
      ptr++;
      out->start = ptr;
      out->end = ptr;
      out->token_type = TOKEN_TYPE_RBRACKET;
      return VEC0_TOKEN_RESULT_SOME;
    } else if (curr == '=') {
      ptr++;
      out->start = ptr;
      out->end = ptr;
      out->token_type = TOKEN_TYPE_EQ;
      return VEC0_TOKEN_RESULT_SOME;
    } else if (curr == '(') {
      ptr++;
      out->start = ptr;
      out->end = ptr;
      out->token_type = TOKEN_TYPE_LPAREN;
      return VEC0_TOKEN_RESULT_SOME;
    } else if (curr == ')') {
      ptr++;
      out->start = ptr;
      out->end = ptr;
      out->token_type = TOKEN_TYPE_RPAREN;
      return VEC0_TOKEN_RESULT_SOME;
    } else if (curr == ',') {
      ptr++;
      out->start = ptr;
      out->end = ptr;
      out->token_type = TOKEN_TYPE_COMMA;
      return VEC0_TOKEN_RESULT_SOME;
    } else if (is_alpha(curr)) {
      char *start = ptr;
      while (ptr < end && (is_alpha(*ptr) || is_digit(*ptr) || *ptr == '_')) {
        ptr++;
      }
      out->start = start;
      out->end = ptr;
      out->token_type = TOKEN_TYPE_IDENTIFIER;
      return VEC0_TOKEN_RESULT_SOME;
    } else if (is_digit(curr)) {
      char *start = ptr;
      while (ptr < end && (is_digit(*ptr))) {
        ptr++;
      }
      out->start = start;
      out->end = ptr;
      out->token_type = TOKEN_TYPE_DIGIT;
      return VEC0_TOKEN_RESULT_SOME;
    } else {
      return VEC0_TOKEN_RESULT_ERROR;
    }
  }
  return VEC0_TOKEN_RESULT_EOF;
}

struct Vec0Scanner {
  char *start;
  char *end;
  char *ptr;
};

void vec0_scanner_init(struct Vec0Scanner *scanner, const char *source,
                       int source_length) {
  scanner->start = (char *)source;
  scanner->end = (char *)source + source_length;
  scanner->ptr = (char *)source;
}
int vec0_scanner_next(struct Vec0Scanner *scanner, struct Vec0Token *out) {
  int rc = vec0_token_next(scanner->start, scanner->end, out);
  if (rc == VEC0_TOKEN_RESULT_SOME) {
    scanner->start = out->end;
  }
  return rc;
}

int vec0_parse_table_option(const char *source, int source_length,
                            char **out_key, int *out_key_length,
                            char **out_value, int *out_value_length) {
  int rc;
  struct Vec0Scanner scanner;
  struct Vec0Token token;
  char *key;
  char *value;
  int keyLength, valueLength;

  vec0_scanner_init(&scanner, source, source_length);

  rc = vec0_scanner_next(&scanner, &token);
  if (rc != VEC0_TOKEN_RESULT_SOME ||
      token.token_type != TOKEN_TYPE_IDENTIFIER) {
    return SQLITE_EMPTY;
  }
  key = token.start;
  keyLength = token.end - token.start;

  rc = vec0_scanner_next(&scanner, &token);
  if (rc != VEC0_TOKEN_RESULT_SOME || token.token_type != TOKEN_TYPE_EQ) {
    return SQLITE_EMPTY;
  }

  rc = vec0_scanner_next(&scanner, &token);
  if (rc != VEC0_TOKEN_RESULT_SOME ||
      !((token.token_type == TOKEN_TYPE_IDENTIFIER) ||
        (token.token_type == TOKEN_TYPE_DIGIT))) {
    return SQLITE_ERROR;
  }
  value = token.start;
  valueLength = token.end - token.start;

  rc = vec0_scanner_next(&scanner, &token);
  if (rc == VEC0_TOKEN_RESULT_EOF) {
    *out_key = key;
    *out_key_length = keyLength;
    *out_value = value;
    *out_value_length = valueLength;
    return SQLITE_OK;
  }
  return SQLITE_ERROR;
}

/**
 * Parse `key = 'string'` (SQL quoting: '' is a quote). Returns SQLITE_EMPTY
 * when source is not this key, SQLITE_ERROR when the value is malformed, and
 * SQLITE_OK with a sqlite3_malloc'd copy of the string in *out.
 */
static int vec0_parse_string_option(const char *source, const char *key, char **out) {
  const char *p = source;
  size_t keyLength = strlen(key);
  while (*p == ' ' || *p == '\t' || *p == '\n') p++;
  if (sqlite3_strnicmp(p, key, (int)keyLength) != 0) return SQLITE_EMPTY;
  p += keyLength;
  while (*p == ' ' || *p == '\t') p++;
  if (*p++ != '=') return SQLITE_EMPTY;
  while (*p == ' ' || *p == '\t') p++;
  if (*p++ != '\'') return SQLITE_ERROR;
  sqlite3_str *str = sqlite3_str_new(NULL);
  for (;; p++) {
    if (*p == 0) { sqlite3_free(sqlite3_str_finish(str)); return SQLITE_ERROR; }
    if (*p == '\'') {
      if (p[1] != '\'') break;
      p++;
    }
    sqlite3_str_appendchar(str, 1, *p);
  }
  p++;
  while (*p == ' ' || *p == '\t' || *p == '\n') p++;
  char *z = sqlite3_str_finish(str);
  if (*p != 0 || !z) { sqlite3_free(z); return z ? SQLITE_ERROR : SQLITE_NOMEM; }
  *out = z;
  return SQLITE_OK;
}

/**
 * @brief Parse an argv[i] entry of a vec0 virtual table definition, and see if
 * it's a PARTITION KEY definition.
 *
 * @param source: argv[i] source string
 * @param source_length: length of the source string
 * @param out_column_name: If it is a partition key, the output column name. Same lifetime
 * as source, points to specific char *
 * @param out_column_name_length: Length of out_column_name in bytes
 * @param out_column_type: SQLITE_TEXT or SQLITE_INTEGER.
 * @return int: SQLITE_EMPTY if not a PK, SQLITE_OK if it is.
 */
static int vec0_scanner_expect_ident(struct Vec0Scanner *scanner,
                                     const char *keyword) {
  struct Vec0Token token;
  if (vec0_scanner_next(scanner, &token) != VEC0_TOKEN_RESULT_SOME ||
      token.token_type != TOKEN_TYPE_IDENTIFIER) {
    return SQLITE_EMPTY;
  }
  return sqlite3_strnicmp(token.start, keyword, token.end - token.start) == 0
             ? SQLITE_OK
             : SQLITE_EMPTY;
}

static int vec0_parse_named_column_type(struct Vec0Scanner *scanner,
                                        int allow_float_blob,
                                        char **out_column_name,
                                        int *out_column_name_length,
                                        int *out_column_type) {
  struct Vec0Token name_tok, type_tok;
  if (vec0_scanner_next(scanner, &name_tok) != VEC0_TOKEN_RESULT_SOME ||
      name_tok.token_type != TOKEN_TYPE_IDENTIFIER) {
    return SQLITE_EMPTY;
  }
  if (vec0_scanner_next(scanner, &type_tok) != VEC0_TOKEN_RESULT_SOME ||
      type_tok.token_type != TOKEN_TYPE_IDENTIFIER) {
    return SQLITE_EMPTY;
  }
  int n = type_tok.end - type_tok.start;
  int column_type;
  if (sqlite3_strnicmp(type_tok.start, "text", n) == 0) {
    column_type = SQLITE_TEXT;
  } else if (sqlite3_strnicmp(type_tok.start, "int", n) == 0 ||
             sqlite3_strnicmp(type_tok.start, "integer", n) == 0) {
    column_type = SQLITE_INTEGER;
  } else if (allow_float_blob &&
             (sqlite3_strnicmp(type_tok.start, "float", n) == 0 ||
              sqlite3_strnicmp(type_tok.start, "double", n) == 0)) {
    column_type = SQLITE_FLOAT;
  } else if (allow_float_blob &&
             sqlite3_strnicmp(type_tok.start, "blob", n) == 0) {
    column_type = SQLITE_BLOB;
  } else {
    return SQLITE_EMPTY;
  }
  *out_column_name = name_tok.start;
  *out_column_name_length = name_tok.end - name_tok.start;
  *out_column_type = column_type;
  return SQLITE_OK;
}

static int vec0_parse_key_definition(const char *source, int source_length,
                                     const char *key_qualifier,
                                     char **out_column_name,
                                     int *out_column_name_length,
                                     int *out_column_type) {
  struct Vec0Scanner scanner;
  char *column_name;
  int column_name_length, column_type;
  vec0_scanner_init(&scanner, source, source_length);
  if (vec0_parse_named_column_type(&scanner, 0, &column_name,
                                   &column_name_length,
                                   &column_type) != SQLITE_OK) {
    return SQLITE_EMPTY;
  }
  if (vec0_scanner_expect_ident(&scanner, key_qualifier) != SQLITE_OK ||
      vec0_scanner_expect_ident(&scanner, "key") != SQLITE_OK) {
    return SQLITE_EMPTY;
  }
  *out_column_name = column_name;
  *out_column_name_length = column_name_length;
  *out_column_type = column_type;
  return SQLITE_OK;
}

int vec0_parse_partition_key_definition(const char *source, int source_length,
                                        char **out_column_name,
                                        int *out_column_name_length,
                                        int *out_column_type) {
  return vec0_parse_key_definition(source, source_length, "partition",
                                   out_column_name, out_column_name_length,
                                   out_column_type);
}

/**
 * @brief Parse an argv[i] entry of a vec0 virtual table definition, and see if
 * it's an auxiliar column definition, ie `+[name] [type]` like `+contents text`
 */
int vec0_parse_auxiliary_column_definition(const char *source,
                                           int source_length,
                                           char **out_column_name,
                                           int *out_column_name_length,
                                           int *out_column_type) {
  struct Vec0Scanner scanner;
  struct Vec0Token token;
  vec0_scanner_init(&scanner, source, source_length);
  if (vec0_scanner_next(&scanner, &token) != VEC0_TOKEN_RESULT_SOME ||
      token.token_type != TOKEN_TYPE_PLUS) {
    return SQLITE_EMPTY;
  }
  return vec0_parse_named_column_type(&scanner, 1, out_column_name,
                                      out_column_name_length, out_column_type);
}

typedef enum {
  VEC0_METADATA_COLUMN_KIND_BOOLEAN,
  VEC0_METADATA_COLUMN_KIND_INTEGER,
  VEC0_METADATA_COLUMN_KIND_FLOAT,
  VEC0_METADATA_COLUMN_KIND_TEXT,
  // future: blob, date, datetime
} vec0_metadata_column_kind;

/**
 * @brief Parse an argv[i] entry of a vec0 virtual table definition, and see if
 * it's an metadata column definition, ie `[name] [type]` like `is_released boolean`
 *
 * @param source: argv[i] source string
 * @param source_length: length of the source string
 * @param out_column_name: If it is a metadata column, the output column name. Same lifetime
 * as source, points to specific char *
 * @param out_column_name_length: Length of out_column_name in bytes
 * @param out_column_type: one of vec0_metadata_column_kind
 * @return int: SQLITE_EMPTY if not an metadata column, SQLITE_OK if it is.
 */
int vec0_parse_metadata_column_definition(const char *source, int source_length,
                                 char **out_column_name,
                                 int *out_column_name_length,
                                 vec0_metadata_column_kind *out_column_type) {
  struct Vec0Scanner scanner;
  struct Vec0Token token;
  char *column_name;
  int column_name_length;
  vec0_metadata_column_kind column_type;
  int rc;
  vec0_scanner_init(&scanner, source, source_length);

  rc = vec0_scanner_next(&scanner, &token);
  if (rc != VEC0_TOKEN_RESULT_SOME ||
      token.token_type != TOKEN_TYPE_IDENTIFIER) {
    return SQLITE_EMPTY;
  }

  column_name = token.start;
  column_name_length = token.end - token.start;

  // Check the next token matches a valid metadata type
  rc = vec0_scanner_next(&scanner, &token);
  if (rc != VEC0_TOKEN_RESULT_SOME ||
      token.token_type != TOKEN_TYPE_IDENTIFIER) {
    return SQLITE_EMPTY;
  }
  char * t = token.start;
  int n = token.end - token.start;
  if (sqlite3_strnicmp(t, "boolean", n) == 0 || sqlite3_strnicmp(t, "bool", n) == 0) {
    column_type = VEC0_METADATA_COLUMN_KIND_BOOLEAN;
  }else if (sqlite3_strnicmp(t, "int64", n) == 0 || sqlite3_strnicmp(t, "integer64", n) == 0 || sqlite3_strnicmp(t, "integer", n) == 0 || sqlite3_strnicmp(t, "int", n) == 0) {
    column_type = VEC0_METADATA_COLUMN_KIND_INTEGER;
  }else if (sqlite3_strnicmp(t, "float", n) == 0 || sqlite3_strnicmp(t, "double", n) == 0 || sqlite3_strnicmp(t, "float64", n) == 0 || sqlite3_strnicmp(t, "f64", n) == 0) {
    column_type = VEC0_METADATA_COLUMN_KIND_FLOAT;
  } else if (sqlite3_strnicmp(t, "text", n) == 0) {
    column_type = VEC0_METADATA_COLUMN_KIND_TEXT;
  } else {
    return SQLITE_EMPTY;
  }

  *out_column_name = column_name;
  *out_column_name_length = column_name_length;
  *out_column_type = column_type;

  return SQLITE_OK;
}

/**
 * @brief Parse an argv[i] entry of a vec0 virtual table definition, and see if
 * it's a PRIMARY KEY definition.
 *
 * @param source: argv[i] source string
 * @param source_length: length of the source string
 * @param out_column_name: If it is a PK, the output column name. Same lifetime
 * as source, points to specific char *
 * @param out_column_name_length: Length of out_column_name in bytes
 * @param out_column_type: SQLITE_TEXT or SQLITE_INTEGER.
 * @return int: SQLITE_EMPTY if not a PK, SQLITE_OK if it is.
 */
int vec0_parse_primary_key_definition(const char *source, int source_length,
                                      char **out_column_name,
                                      int *out_column_name_length,
                                      int *out_column_type) {
  return vec0_parse_key_definition(source, source_length, "primary",
                                   out_column_name, out_column_name_length,
                                   out_column_type);
}

enum Vec0DistanceMetrics {
  VEC0_DISTANCE_METRIC_L2 = 1,
  VEC0_DISTANCE_METRIC_COSINE = 2,
  VEC0_DISTANCE_METRIC_L1 = 3,
  VEC0_DISTANCE_METRIC_DOT = 4,
};

typedef f32 (*vec0_distance_fn)(const void *a, const void *b, const void *dims);

static f32 distance_l1_f32_as_f32(const void *a, const void *b, const void *d) {
  return (f32)distance_l1_f32(a, b, d);
}
static f32 distance_l1_int8_as_f32(const void *a, const void *b, const void *d) {
  return (f32)distance_l1_int8(a, b, d);
}

/**
 * The distance kernel for an element type and metric: the one table every
 * exact distance in vec0 goes through. Hot loops resolve it once.
 */
static vec0_distance_fn vec0_distance_resolve(enum VectorElementType elementType,
                                              enum Vec0DistanceMetrics metric) {
  switch (elementType) {
    case SQLITE_VEC_ELEMENT_TYPE_FLOAT32:
      switch (metric) {
        case VEC0_DISTANCE_METRIC_L2: return distance_l2_sqr_float;
        case VEC0_DISTANCE_METRIC_COSINE: return distance_cosine_float;
        case VEC0_DISTANCE_METRIC_L1: return distance_l1_f32_as_f32;
        case VEC0_DISTANCE_METRIC_DOT: return distance_dot_float;
      }
      break;
    case SQLITE_VEC_ELEMENT_TYPE_INT8:
      switch (metric) {
        case VEC0_DISTANCE_METRIC_L2: return distance_l2_sqr_int8;
        case VEC0_DISTANCE_METRIC_COSINE: return distance_cosine_int8;
        case VEC0_DISTANCE_METRIC_L1: return distance_l1_int8_as_f32;
        case VEC0_DISTANCE_METRIC_DOT: return distance_dot_int8;
      }
      break;
    case SQLITE_VEC_ELEMENT_TYPE_BIT:
      return distance_hamming;
  }
  return distance_l2_sqr_float;  // unreachable: types and metrics are validated
}

/**
 * Distance between two full-precision vectors of the given element type and
 * metric. Shared by every index implementation.
 */
static f32 vec0_distance_full(
    const void *a, const void *b, size_t dimensions,
    enum VectorElementType elementType,
    enum Vec0DistanceMetrics metric) {
  return vec0_distance_resolve(elementType, metric)(a, b, &dimensions);
}

enum Vec0IndexType {
  VEC0_INDEX_TYPE_FLAT = 1,
#if SQLITE_VEC_ENABLE_RESCORE
  VEC0_INDEX_TYPE_RESCORE = 2,
#endif
  VEC0_INDEX_TYPE_IVF = 3,
  VEC0_INDEX_TYPE_DISKANN = 4,
  VEC0_INDEX_TYPE_HNSW = 5,
};

#if SQLITE_VEC_ENABLE_RESCORE
enum Vec0RescoreQuantizerType {
  VEC0_RESCORE_QUANTIZER_BIT = 1,
  VEC0_RESCORE_QUANTIZER_INT8 = 2,
};

struct Vec0RescoreConfig {
  enum Vec0RescoreQuantizerType quantizer_type;
  int oversample;          // CREATE-time default
  int oversample_search;   // runtime override (0 = use default)
};
#endif

#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
enum Vec0IvfQuantizer {
  VEC0_IVF_QUANTIZER_NONE = 0,
  VEC0_IVF_QUANTIZER_INT8 = 1,
  VEC0_IVF_QUANTIZER_BINARY = 2,
  VEC0_IVF_QUANTIZER_RABITQ = 3,
  VEC0_IVF_QUANTIZER_FP16 = 4,
  VEC0_IVF_QUANTIZER_BF16 = 5,
  VEC0_IVF_QUANTIZER_INT4 = 6,
};

struct Vec0IvfConfig {
  int nlist;       // number of centroids (0 = deferred)
  int nprobe;      // cells to probe at query time
  int quantizer;   // VEC0_IVF_QUANTIZER_NONE / INT8 / BINARY
  int oversample;  // >= 1 (1 = no oversampling)
};
#else
struct Vec0IvfConfig { char _unused; };
#endif

// ============================================================
// DiskANN types and constants
// ============================================================

#define VEC0_DISKANN_DEFAULT_N_NEIGHBORS 72
#define VEC0_DISKANN_MAX_N_NEIGHBORS 256
#define VEC0_DISKANN_DEFAULT_SEARCH_LIST_SIZE 128
#define VEC0_DISKANN_DEFAULT_ALPHA 1.2f

/**
 * Quantizer type used for compressing neighbor vectors in the DiskANN graph.
 */
enum Vec0DiskannQuantizerType {
  VEC0_DISKANN_QUANTIZER_BINARY = 1,   // 1 bit per dimension (1/32 compression)
  VEC0_DISKANN_QUANTIZER_INT8   = 2,   // 1 byte per dimension (1/4 compression)
};

/**
 * Configuration for an HNSW index on a single vector column.
 * Parsed from `INDEXED BY hnsw(m=16, ef_construction=200, ef_search=64)`.
 */
struct Vec0HnswConfig {
  int m;                // max neighbors per node above level 0 (2*m at level 0)
  int ef_construction;  // beam width while inserting
  int ef_search;        // beam width while querying; at least k
  int cache_mb;         // per-connection vector/edge cache budget; 0 disables
  int quantizer;        // VEC0_HNSW_QUANTIZER_*: search on codes, rerank exactly
};

/**
 * Configuration for a DiskANN index on a single vector column.
 * Parsed from `INDEXED BY diskann(neighbor_quantizer=binary, n_neighbors=72)`.
 */
struct Vec0DiskannConfig {
  // Quantizer type for neighbor vectors
  enum Vec0DiskannQuantizerType quantizer_type;

  // Maximum number of neighbors per node (R in the paper). Must be divisible by 8.
  int n_neighbors;

  // Search list size (L in the paper) — unified default for both insert and query.
  int search_list_size;

  // Per-path overrides (0 = fall back to search_list_size).
  int search_list_size_search;
  int search_list_size_insert;

  // Alpha parameter for RobustPrune (distance scaling factor, typically 1.0-1.5)
  f32 alpha;

  // Buffer threshold for batched inserts. When > 0, inserts go into a flat
  // buffer table and are flushed into the graph when the buffer reaches this
  // size. 0 = disabled (legacy per-row insert behavior).
  int buffer_threshold;
};

/**
 * Represents a single candidate during greedy beam search.
 * Used in priority queues / sorted arrays during LM-Search.
 */
struct Vec0DiskannCandidate {
  i64 rowid;
  f32 distance;
  int visited;   // 1 if this candidate's neighbors have been explored
  int confirmed; // 1 if full-precision vector was successfully read (node exists)
};

/**
 * Returns the byte size of a quantized vector for the given quantizer type
 * and number of dimensions.
 */
size_t diskann_quantized_vector_byte_size(
    enum Vec0DiskannQuantizerType quantizer_type, size_t dimensions) {
  switch (quantizer_type) {
    case VEC0_DISKANN_QUANTIZER_BINARY:
      return dimensions / CHAR_BIT;  // 1 bit per dimension
    case VEC0_DISKANN_QUANTIZER_INT8:
      return dimensions * sizeof(i8);  // 1 byte per dimension
  }
  return 0;
}

struct VectorColumnDefinition {
  char *name;
  int name_length;
  size_t dimensions;
  enum VectorElementType element_type;
  enum Vec0DistanceMetrics distance_metric;
  enum Vec0IndexType index_type;
#if SQLITE_VEC_ENABLE_RESCORE
  struct Vec0RescoreConfig rescore;
#endif
  struct Vec0IvfConfig ivf;
  struct Vec0DiskannConfig diskann;
  struct Vec0HnswConfig hnsw;
};

/**
 * Compute pairwise distance between two vectors stored in the vec0 table's
 * native format, with the column's element type and metric.
 */
static f32 vec0_compute_distance(struct VectorColumnDefinition *vector_column,
                                 const void *a, const void *b) {
  return vec0_distance_full(a, b, vector_column->dimensions,
                            vector_column->element_type,
                            vector_column->distance_metric);
}

struct Vec0PartitionColumnDefinition {
  int type;
  char * name;
  int name_length;
};

struct Vec0AuxiliaryColumnDefinition {
  int type;
  char * name;
  int name_length;
};
struct Vec0MetadataColumnDefinition {
  vec0_metadata_column_kind kind;
  char * name;
  int name_length;
};

size_t vector_byte_size(enum VectorElementType element_type,
                        size_t dimensions) {
  switch (element_type) {
  case SQLITE_VEC_ELEMENT_TYPE_FLOAT32:
    return dimensions * sizeof(f32);
  case SQLITE_VEC_ELEMENT_TYPE_INT8:
    return dimensions * sizeof(i8);
  case SQLITE_VEC_ELEMENT_TYPE_BIT:
    return dimensions / CHAR_BIT;
  }
  return 0;
}

size_t vector_column_byte_size(struct VectorColumnDefinition column) {
  return vector_byte_size(column.element_type, column.dimensions);
}

#if SQLITE_VEC_ENABLE_RESCORE
/**
 * @brief Parse rescore options from an "INDEXED BY rescore(...)" clause.
 *
 * @param scanner Scanner positioned right after the opening '(' of rescore(...)
 * @param outConfig Output rescore config
 * @param pzErr Error message output
 * @return int SQLITE_OK on success, SQLITE_ERROR on error.
 */
static int vec0_parse_rescore_options(struct Vec0Scanner *scanner,
                                      struct Vec0RescoreConfig *outConfig,
                                      char **pzErr) {
  struct Vec0Token token;
  int rc;
  int hasQuantizer = 0;
  outConfig->oversample = 8;
  outConfig->quantizer_type = 0;

  while (1) {
    rc = vec0_scanner_next(scanner, &token);
    if (rc == VEC0_TOKEN_RESULT_EOF) {
      break;
    }
    // ')' closes rescore options
    if (rc == VEC0_TOKEN_RESULT_SOME && token.token_type == TOKEN_TYPE_RPAREN) {
      break;
    }
    if (rc != VEC0_TOKEN_RESULT_SOME || token.token_type != TOKEN_TYPE_IDENTIFIER) {
      *pzErr = sqlite3_mprintf("Expected option name in rescore(...)");
      return SQLITE_ERROR;
    }

    char *key = token.start;
    int keyLength = token.end - token.start;

    // expect '='
    rc = vec0_scanner_next(scanner, &token);
    if (rc != VEC0_TOKEN_RESULT_SOME || token.token_type != TOKEN_TYPE_EQ) {
      *pzErr = sqlite3_mprintf("Expected '=' after option name in rescore(...)");
      return SQLITE_ERROR;
    }

    // value
    rc = vec0_scanner_next(scanner, &token);
    if (rc != VEC0_TOKEN_RESULT_SOME) {
      *pzErr = sqlite3_mprintf("Expected value after '=' in rescore(...)");
      return SQLITE_ERROR;
    }

    if (sqlite3_strnicmp(key, "quantizer", keyLength) == 0) {
      if (token.token_type != TOKEN_TYPE_IDENTIFIER) {
        *pzErr = sqlite3_mprintf("Expected identifier for quantizer value in rescore(...)");
        return SQLITE_ERROR;
      }
      int valLen = token.end - token.start;
      if (sqlite3_strnicmp(token.start, "bit", valLen) == 0) {
        outConfig->quantizer_type = VEC0_RESCORE_QUANTIZER_BIT;
      } else if (sqlite3_strnicmp(token.start, "int8", valLen) == 0) {
        outConfig->quantizer_type = VEC0_RESCORE_QUANTIZER_INT8;
      } else {
        *pzErr = sqlite3_mprintf("Unknown quantizer type '%.*s' in rescore(...). Expected 'bit' or 'int8'.", valLen, token.start);
        return SQLITE_ERROR;
      }
      hasQuantizer = 1;
    } else if (sqlite3_strnicmp(key, "oversample", keyLength) == 0) {
      if (token.token_type != TOKEN_TYPE_DIGIT) {
        *pzErr = sqlite3_mprintf("Expected integer for oversample value in rescore(...)");
        return SQLITE_ERROR;
      }
      outConfig->oversample = atoi(token.start);
      if (outConfig->oversample <= 0 || outConfig->oversample > 128) {
        *pzErr = sqlite3_mprintf("oversample in rescore(...) must be between 1 and 128, got %d", outConfig->oversample);
        return SQLITE_ERROR;
      }
    } else {
      *pzErr = sqlite3_mprintf("Unknown option '%.*s' in rescore(...)", keyLength, key);
      return SQLITE_ERROR;
    }

    // optional comma between options
    rc = vec0_scanner_next(scanner, &token);
    if (rc == VEC0_TOKEN_RESULT_EOF) {
      break;
    }
    if (rc == VEC0_TOKEN_RESULT_SOME && token.token_type == TOKEN_TYPE_RPAREN) {
      break;
    }
    if (rc == VEC0_TOKEN_RESULT_SOME && token.token_type == TOKEN_TYPE_COMMA) {
      continue;
    }
    // If it's not a comma or rparen, it might be the next key — push back isn't
    // possible with this scanner, so we'll treat unexpected tokens as errors
    *pzErr = sqlite3_mprintf("Unexpected token in rescore(...) options");
    return SQLITE_ERROR;
  }

  if (!hasQuantizer) {
    *pzErr = sqlite3_mprintf("rescore(...) requires a 'quantizer' option (quantizer=bit or quantizer=int8)");
    return SQLITE_ERROR;
  }

  return SQLITE_OK;
}
#endif /* SQLITE_VEC_ENABLE_RESCORE */

/**
 * @brief Parse an vec0 vtab argv[i] column definition and see if
 * it's a vector column defintion, ex `contents_embedding float[768]`.
 *
 * @param source vec0 argv[i] item
 * @param source_length length of source in bytes
 * @param outColumn Output the parse vector column to this struct, if success
 * @return int SQLITE_OK on success, SQLITE_EMPTY is it's not a vector column
 * definition, SQLITE_ERROR on error.
 */
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
// Forward declaration — defined in sqlite-vec-ivf.c
static int vec0_parse_ivf_options(struct Vec0Scanner *scanner,
                                   struct Vec0IvfConfig *config);
#endif
#if SQLITE_VEC_ENABLE_HNSW
// Forward declaration — defined in sqlite-vec-hnsw.c
static int vec0_parse_hnsw_options(struct Vec0Scanner *scanner,
                                   struct Vec0HnswConfig *config);
#endif

/**
 * Parse the options inside diskann(...) parentheses.
 * Scanner should be positioned right before the '(' token.
 *
 * Recognized options:
 *   neighbor_quantizer = binary | int8       (required)
 *   n_neighbors = <integer>                  (optional, default 72)
 *   search_list_size = <integer>             (optional, default 128)
 */
static int vec0_parse_diskann_options(struct Vec0Scanner *scanner,
                                       struct Vec0DiskannConfig *config) {
  int rc;
  struct Vec0Token token;
  int hasQuantizer = 0;

  // Set defaults
  config->n_neighbors = VEC0_DISKANN_DEFAULT_N_NEIGHBORS;
  config->search_list_size = VEC0_DISKANN_DEFAULT_SEARCH_LIST_SIZE;
  config->search_list_size_search = 0;
  config->search_list_size_insert = 0;
  config->alpha = VEC0_DISKANN_DEFAULT_ALPHA;
  config->buffer_threshold = 0;
  int hasSearchListSize = 0;
  int hasSearchListSizeSplit = 0;

  // Expect '('
  rc = vec0_scanner_next(scanner, &token);
  if (rc != VEC0_TOKEN_RESULT_SOME || token.token_type != TOKEN_TYPE_LPAREN) {
    return SQLITE_ERROR;
  }

  while (1) {
    // key
    rc = vec0_scanner_next(scanner, &token);
    if (rc == VEC0_TOKEN_RESULT_SOME && token.token_type == TOKEN_TYPE_RPAREN) {
      break;  // empty parens or trailing comma
    }
    if (rc != VEC0_TOKEN_RESULT_SOME || token.token_type != TOKEN_TYPE_IDENTIFIER) {
      return SQLITE_ERROR;
    }
    char *optKey = token.start;
    int optKeyLen = token.end - token.start;

    // '='
    rc = vec0_scanner_next(scanner, &token);
    if (rc != VEC0_TOKEN_RESULT_SOME || token.token_type != TOKEN_TYPE_EQ) {
      return SQLITE_ERROR;
    }

    // value (identifier or digit)
    rc = vec0_scanner_next(scanner, &token);
    if (rc != VEC0_TOKEN_RESULT_SOME) {
      return SQLITE_ERROR;
    }
    char *optVal = token.start;
    int optValLen = token.end - token.start;

    if (sqlite3_strnicmp(optKey, "neighbor_quantizer", optKeyLen) == 0) {
      if (sqlite3_strnicmp(optVal, "binary", optValLen) == 0) {
        config->quantizer_type = VEC0_DISKANN_QUANTIZER_BINARY;
      } else if (sqlite3_strnicmp(optVal, "int8", optValLen) == 0) {
        config->quantizer_type = VEC0_DISKANN_QUANTIZER_INT8;
      } else {
        return SQLITE_ERROR;  // unknown quantizer
      }
      hasQuantizer = 1;
    } else if (sqlite3_strnicmp(optKey, "n_neighbors", optKeyLen) == 0) {
      config->n_neighbors = atoi(optVal);
      if (config->n_neighbors <= 0 || (config->n_neighbors % 8) != 0 ||
          config->n_neighbors > VEC0_DISKANN_MAX_N_NEIGHBORS) {
        return SQLITE_ERROR;
      }
    } else if (sqlite3_strnicmp(optKey, "search_list_size_search", optKeyLen) == 0 && optKeyLen == 23) {
      config->search_list_size_search = atoi(optVal);
      if (config->search_list_size_search <= 0) {
        return SQLITE_ERROR;
      }
      hasSearchListSizeSplit = 1;
    } else if (sqlite3_strnicmp(optKey, "search_list_size_insert", optKeyLen) == 0 && optKeyLen == 23) {
      config->search_list_size_insert = atoi(optVal);
      if (config->search_list_size_insert <= 0) {
        return SQLITE_ERROR;
      }
      hasSearchListSizeSplit = 1;
    } else if (sqlite3_strnicmp(optKey, "search_list_size", optKeyLen) == 0) {
      config->search_list_size = atoi(optVal);
      if (config->search_list_size <= 0) {
        return SQLITE_ERROR;
      }
      hasSearchListSize = 1;
    } else if (sqlite3_strnicmp(optKey, "buffer_threshold", optKeyLen) == 0) {
      config->buffer_threshold = atoi(optVal);
      if (config->buffer_threshold < 0) {
        return SQLITE_ERROR;
      }
    } else {
      return SQLITE_ERROR;  // unknown option
    }

    // Expect ',' or ')'
    rc = vec0_scanner_next(scanner, &token);
    if (rc == VEC0_TOKEN_RESULT_SOME && token.token_type == TOKEN_TYPE_RPAREN) {
      break;
    }
    if (rc != VEC0_TOKEN_RESULT_SOME || token.token_type != TOKEN_TYPE_COMMA) {
      return SQLITE_ERROR;
    }
  }

  if (!hasQuantizer) {
    return SQLITE_ERROR;  // neighbor_quantizer is required
  }

  if (hasSearchListSize && hasSearchListSizeSplit) {
    return SQLITE_ERROR;  // cannot mix search_list_size with search_list_size_search/insert
  }

  return SQLITE_OK;
}

int vec0_parse_vector_column(const char *source, int source_length,
                        struct VectorColumnDefinition *outColumn) {
  // parses a vector column definition like so:
  // "abc float[123]", "abc_123 bit[1234]", eetc.
  // https://github.com/asg017/sqlite-vec/issues/46
  int rc;
  struct Vec0Scanner scanner;
  struct Vec0Token token;

  char *name;
  int nameLength;
  enum VectorElementType elementType;
  enum Vec0DistanceMetrics distanceMetric = VEC0_DISTANCE_METRIC_L2;
  enum Vec0IndexType indexType = VEC0_INDEX_TYPE_FLAT;
#if SQLITE_VEC_ENABLE_RESCORE
  struct Vec0RescoreConfig rescoreConfig;
  memset(&rescoreConfig, 0, sizeof(rescoreConfig));
#endif
  struct Vec0IvfConfig ivfConfig;
  memset(&ivfConfig, 0, sizeof(ivfConfig));
  struct Vec0DiskannConfig diskannConfig;
  memset(&diskannConfig, 0, sizeof(diskannConfig));
  struct Vec0HnswConfig hnswConfig;
  memset(&hnswConfig, 0, sizeof(hnswConfig));
  int dimensions;
  vec0_scanner_init(&scanner, source, source_length);

  // starts with an identifier
  rc = vec0_scanner_next(&scanner, &token);

  if (rc != VEC0_TOKEN_RESULT_SOME ||
      token.token_type != TOKEN_TYPE_IDENTIFIER) {
    return SQLITE_EMPTY;
  }

  name = token.start;
  nameLength = token.end - token.start;

  // vector column type comes next: float, int, or bit
  rc = vec0_scanner_next(&scanner, &token);

  if (rc != VEC0_TOKEN_RESULT_SOME ||
      token.token_type != TOKEN_TYPE_IDENTIFIER) {
    return SQLITE_EMPTY;
  }
  // Match the full identifier, not just a prefix: `sqlite3_strnicmp` only
  // compares the given number of bytes, so a bare prefix check would coerce
  // typos and lookalikes (e.g. `float16`, `bitcoin`) to a real type instead of
  // rejecting them.
  const int typeLength = token.end - token.start;
  if ((typeLength == 5 && sqlite3_strnicmp(token.start, "float", 5) == 0) ||
      (typeLength == 7 && sqlite3_strnicmp(token.start, "float32", 7) == 0) ||
      (typeLength == 3 && sqlite3_strnicmp(token.start, "f32", 3) == 0)) {
    elementType = SQLITE_VEC_ELEMENT_TYPE_FLOAT32;
  } else if ((typeLength == 4 && sqlite3_strnicmp(token.start, "int8", 4) == 0) ||
             (typeLength == 2 && sqlite3_strnicmp(token.start, "i8", 2) == 0)) {
    elementType = SQLITE_VEC_ELEMENT_TYPE_INT8;
  } else if (typeLength == 3 && sqlite3_strnicmp(token.start, "bit", 3) == 0) {
    elementType = SQLITE_VEC_ELEMENT_TYPE_BIT;
  } else {
    return SQLITE_EMPTY;
  }

  // left '[' bracket
  rc = vec0_scanner_next(&scanner, &token);
  if (rc != VEC0_TOKEN_RESULT_SOME || token.token_type != TOKEN_TYPE_LBRACKET) {
    return SQLITE_EMPTY;
  }

  // digit, for vector dimension length
  rc = vec0_scanner_next(&scanner, &token);
  if (rc != VEC0_TOKEN_RESULT_SOME || token.token_type != TOKEN_TYPE_DIGIT) {
    return SQLITE_ERROR;
  }
  dimensions = atoi(token.start);
  if (dimensions <= 0) {
    return SQLITE_ERROR;
  }

  // // right ']' bracket
  rc = vec0_scanner_next(&scanner, &token);
  if (rc != VEC0_TOKEN_RESULT_SOME || token.token_type != TOKEN_TYPE_RBRACKET) {
    return SQLITE_ERROR;
  }

  // any other tokens left should be column-level options , ex `key=value`
  // ex `distance_metric=L2 distance_metric=cosine` should error
  while (1) {
    // should be EOF or identifier (option key)
    rc = vec0_scanner_next(&scanner, &token);
    if (rc == VEC0_TOKEN_RESULT_EOF) {
      break;
    }

    if (rc != VEC0_TOKEN_RESULT_SOME ||
        token.token_type != TOKEN_TYPE_IDENTIFIER) {
      return SQLITE_ERROR;
    }

    char *key = token.start;
    int keyLength = token.end - token.start;

    if (sqlite3_strnicmp(key, "distance_metric", keyLength) == 0) {

      if (elementType == SQLITE_VEC_ELEMENT_TYPE_BIT) {
        return SQLITE_ERROR;
      }
      // ensure equal sign after distance_metric
      rc = vec0_scanner_next(&scanner, &token);
      if (rc != VEC0_TOKEN_RESULT_SOME || token.token_type != TOKEN_TYPE_EQ) {
        return SQLITE_ERROR;
      }

      // distance_metric value, an identifier (L2, cosine, etc)
      rc = vec0_scanner_next(&scanner, &token);
      if (rc != VEC0_TOKEN_RESULT_SOME ||
          token.token_type != TOKEN_TYPE_IDENTIFIER) {
        return SQLITE_ERROR;
      }

      char *value = token.start;
      int valueLength = token.end - token.start;
      if (sqlite3_strnicmp(value, "l2", valueLength) == 0) {
        distanceMetric = VEC0_DISTANCE_METRIC_L2;
      } else if (sqlite3_strnicmp(value, "l1", valueLength) == 0) {
        distanceMetric = VEC0_DISTANCE_METRIC_L1;
      } else if (sqlite3_strnicmp(value, "cosine", valueLength) == 0) {
        distanceMetric = VEC0_DISTANCE_METRIC_COSINE;
      } else if (sqlite3_strnicmp(value, "dot", valueLength) == 0) {
        distanceMetric = VEC0_DISTANCE_METRIC_DOT;
      } else {
        return SQLITE_ERROR;
      }
    }
    // INDEXED BY flat() | rescore(...)
    else if (sqlite3_strnicmp(key, "indexed", keyLength) == 0) {
      // expect "by"
      rc = vec0_scanner_next(&scanner, &token);
      if (rc != VEC0_TOKEN_RESULT_SOME ||
          token.token_type != TOKEN_TYPE_IDENTIFIER ||
          sqlite3_strnicmp(token.start, "by", token.end - token.start) != 0) {
        return SQLITE_ERROR;
      }
      // expect index type name
      rc = vec0_scanner_next(&scanner, &token);
      if (rc != VEC0_TOKEN_RESULT_SOME ||
          token.token_type != TOKEN_TYPE_IDENTIFIER) {
        return SQLITE_ERROR;
      }
      int indexNameLen = token.end - token.start;
      if (sqlite3_strnicmp(token.start, "flat", indexNameLen) == 0) {
        indexType = VEC0_INDEX_TYPE_FLAT;
        // expect '('
        rc = vec0_scanner_next(&scanner, &token);
        if (rc != VEC0_TOKEN_RESULT_SOME ||
            token.token_type != TOKEN_TYPE_LPAREN) {
          return SQLITE_ERROR;
        }
        // expect ')'
        rc = vec0_scanner_next(&scanner, &token);
        if (rc != VEC0_TOKEN_RESULT_SOME ||
            token.token_type != TOKEN_TYPE_RPAREN) {
          return SQLITE_ERROR;
        }
      }
#if SQLITE_VEC_ENABLE_RESCORE
      else if (sqlite3_strnicmp(token.start, "rescore", indexNameLen) == 0) {
        indexType = VEC0_INDEX_TYPE_RESCORE;
        if (elementType != SQLITE_VEC_ELEMENT_TYPE_FLOAT32) {
          return SQLITE_ERROR;
        }
        // expect '('
        rc = vec0_scanner_next(&scanner, &token);
        if (rc != VEC0_TOKEN_RESULT_SOME || token.token_type != TOKEN_TYPE_LPAREN) {
          return SQLITE_ERROR;
        }
        char *rescoreErr = NULL;
        rc = vec0_parse_rescore_options(&scanner, &rescoreConfig, &rescoreErr);
        if (rc != SQLITE_OK) {
          if (rescoreErr) sqlite3_free(rescoreErr);
          return SQLITE_ERROR;
        }
        // validate dimensions for bit quantizer
        if (rescoreConfig.quantizer_type == VEC0_RESCORE_QUANTIZER_BIT &&
            (dimensions % CHAR_BIT) != 0) {
          return SQLITE_ERROR;
        }
      }
#endif
      else if (sqlite3_strnicmp(token.start, "ivf", indexNameLen) == 0) {
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
        indexType = VEC0_INDEX_TYPE_IVF;
        if (elementType != SQLITE_VEC_ELEMENT_TYPE_FLOAT32) {
          return SQLITE_ERROR;
        }
        memset(&ivfConfig, 0, sizeof(ivfConfig));
        rc = vec0_parse_ivf_options(&scanner, &ivfConfig);
        if (rc != SQLITE_OK) {
          return SQLITE_ERROR;
        }
        if ((ivfConfig.quantizer == VEC0_IVF_QUANTIZER_BINARY ||
             ivfConfig.quantizer == VEC0_IVF_QUANTIZER_RABITQ) && (dimensions % 8) != 0) {
          return SQLITE_ERROR;
        }
        if (ivfConfig.quantizer == VEC0_IVF_QUANTIZER_INT4 && (dimensions % 2) != 0) {
          return SQLITE_ERROR;
        }
#else
        return SQLITE_ERROR; // IVF not compiled in
#endif
      } else if (sqlite3_strnicmp(token.start, "diskann", indexNameLen) == 0) {
#if SQLITE_VEC_ENABLE_DISKANN
        indexType = VEC0_INDEX_TYPE_DISKANN;
        rc = vec0_parse_diskann_options(&scanner, &diskannConfig);
        if (rc != SQLITE_OK) {
          return rc;
        }
#else
        return SQLITE_ERROR;
#endif
      } else if (indexNameLen == 4 && sqlite3_strnicmp(token.start, "hnsw", 4) == 0) {
#if SQLITE_VEC_ENABLE_HNSW
        indexType = VEC0_INDEX_TYPE_HNSW;
        rc = vec0_parse_hnsw_options(&scanner, &hnswConfig);
        if (rc != SQLITE_OK) {
          return rc;
        }
#else
        return SQLITE_ERROR;
#endif
      } else {
        // unknown index type
        return SQLITE_ERROR;
      }
    }
    // unknown key
    else {
      return SQLITE_ERROR;
    }
  }

  outColumn->name = sqlite3_mprintf("%.*s", nameLength, name);
  if (!outColumn->name) {
    return SQLITE_ERROR;
  }
  outColumn->name_length = nameLength;
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  // RaBitQ estimates inner products, which covers L2 and cosine but not L1
  if (indexType == VEC0_INDEX_TYPE_IVF &&
      ivfConfig.quantizer == VEC0_IVF_QUANTIZER_RABITQ &&
      distanceMetric == VEC0_DISTANCE_METRIC_L1) {
    return SQLITE_ERROR;
  }
#endif
  outColumn->distance_metric = distanceMetric;
  outColumn->element_type = elementType;
  outColumn->dimensions = dimensions;
  outColumn->index_type = indexType;
#if SQLITE_VEC_ENABLE_RESCORE
  outColumn->rescore = rescoreConfig;
#endif
  outColumn->ivf = ivfConfig;
  outColumn->diskann = diskannConfig;
  outColumn->hnsw = hnswConfig;
  return SQLITE_OK;
}

#pragma region vec_each table function

typedef struct vec_each_vtab vec_each_vtab;
struct vec_each_vtab {
  sqlite3_vtab base;
};

typedef struct vec_each_cursor vec_each_cursor;
struct vec_each_cursor {
  sqlite3_vtab_cursor base;
  i64 iRowid;
  enum VectorElementType vector_type;
  void *vector;
  size_t dimensions;
  vector_cleanup cleanup;
};

static int vec_eachConnect(sqlite3 *db, void *pAux, int argc,
                           const char *const *argv, sqlite3_vtab **ppVtab,
                           char **pzErr) {
  UNUSED_PARAMETER(pAux);
  UNUSED_PARAMETER(argc);
  UNUSED_PARAMETER(argv);
  UNUSED_PARAMETER(pzErr);
  vec_each_vtab *pNew;
  int rc;

  rc = sqlite3_declare_vtab(db, "CREATE TABLE x(value, vector hidden)");
#define VEC_EACH_COLUMN_VALUE 0
#define VEC_EACH_COLUMN_VECTOR 1
  if (rc == SQLITE_OK) {
    pNew = sqlite3_malloc(sizeof(*pNew));
    *ppVtab = (sqlite3_vtab *)pNew;
    if (pNew == 0)
      return SQLITE_NOMEM;
    memset(pNew, 0, sizeof(*pNew));
  }
  return rc;
}

static int vec_eachDisconnect(sqlite3_vtab *pVtab) {
  vec_each_vtab *p = (vec_each_vtab *)pVtab;
  sqlite3_free(p);
  return SQLITE_OK;
}

static int vec_eachOpen(sqlite3_vtab *p, sqlite3_vtab_cursor **ppCursor) {
  UNUSED_PARAMETER(p);
  vec_each_cursor *pCur;
  pCur = sqlite3_malloc(sizeof(*pCur));
  if (pCur == 0)
    return SQLITE_NOMEM;
  memset(pCur, 0, sizeof(*pCur));
  *ppCursor = &pCur->base;
  return SQLITE_OK;
}

static int vec_eachClose(sqlite3_vtab_cursor *cur) {
  vec_each_cursor *pCur = (vec_each_cursor *)cur;
  if(pCur->vector) {
    pCur->cleanup(pCur->vector);
  }
  sqlite3_free(pCur);
  return SQLITE_OK;
}

static int vec_eachBestIndex(sqlite3_vtab *pVTab,
                             sqlite3_index_info *pIdxInfo) {
  UNUSED_PARAMETER(pVTab);
  int hasVector = 0;
  for (int i = 0; i < pIdxInfo->nConstraint; i++) {
    const struct sqlite3_index_constraint *pCons = &pIdxInfo->aConstraint[i];
    // printf("i=%d iColumn=%d, op=%d, usable=%d\n", i, pCons->iColumn,
    // pCons->op, pCons->usable);
    switch (pCons->iColumn) {
    case VEC_EACH_COLUMN_VECTOR: {
      if (pCons->op == SQLITE_INDEX_CONSTRAINT_EQ && pCons->usable) {
        hasVector = 1;
        pIdxInfo->aConstraintUsage[i].argvIndex = 1;
        pIdxInfo->aConstraintUsage[i].omit = 1;
      }
      break;
    }
    }
  }
  if (!hasVector) {
    return SQLITE_CONSTRAINT;
  }

  pIdxInfo->estimatedCost = (double)100000;
  pIdxInfo->estimatedRows = 100000;

  return SQLITE_OK;
}

static int vec_eachFilter(sqlite3_vtab_cursor *pVtabCursor, int idxNum,
                          const char *idxStr, int argc, sqlite3_value **argv) {
  UNUSED_PARAMETER(idxNum);
  UNUSED_PARAMETER(idxStr);
  assert(argc == 1);
  vec_each_cursor *pCur = (vec_each_cursor *)pVtabCursor;

  if (pCur->vector) {
    pCur->cleanup(pCur->vector);
    pCur->vector = NULL;
  }

  char *pzErrMsg;
  int rc = vector_from_value(argv[0], &pCur->vector, &pCur->dimensions,
                             &pCur->vector_type, &pCur->cleanup, &pzErrMsg);
  if (rc != SQLITE_OK) {
    sqlite3_free(pzErrMsg);
    return SQLITE_ERROR;
  }
  pCur->iRowid = 0;
  return SQLITE_OK;
}

static int vec_eachRowid(sqlite3_vtab_cursor *cur, sqlite_int64 *pRowid) {
  vec_each_cursor *pCur = (vec_each_cursor *)cur;
  *pRowid = pCur->iRowid;
  return SQLITE_OK;
}

static int vec_eachEof(sqlite3_vtab_cursor *cur) {
  vec_each_cursor *pCur = (vec_each_cursor *)cur;
  return pCur->iRowid >= (i64)pCur->dimensions;
}

static int vec_eachNext(sqlite3_vtab_cursor *cur) {
  vec_each_cursor *pCur = (vec_each_cursor *)cur;
  pCur->iRowid++;
  return SQLITE_OK;
}

static int vec_eachColumn(sqlite3_vtab_cursor *cur, sqlite3_context *context,
                          int i) {
  vec_each_cursor *pCur = (vec_each_cursor *)cur;
  switch (i) {
  case VEC_EACH_COLUMN_VALUE:
    switch (pCur->vector_type) {
    case SQLITE_VEC_ELEMENT_TYPE_FLOAT32: {
      sqlite3_result_double(context, ((f32 *)pCur->vector)[pCur->iRowid]);
      break;
    }
    case SQLITE_VEC_ELEMENT_TYPE_BIT: {
      u8 x = ((u8 *)pCur->vector)[pCur->iRowid / CHAR_BIT];
      sqlite3_result_int(context,
                         (x >> (pCur->iRowid % CHAR_BIT)) & 1);
      break;
    }
    case SQLITE_VEC_ELEMENT_TYPE_INT8: {
      sqlite3_result_int(context, ((i8 *)pCur->vector)[pCur->iRowid]);
      break;
    }
    }

    break;
  }
  return SQLITE_OK;
}

static sqlite3_module vec_eachModule = {
    /* iVersion    */ 0,
    /* xCreate     */ 0,
    /* xConnect    */ vec_eachConnect,
    /* xBestIndex  */ vec_eachBestIndex,
    /* xDisconnect */ vec_eachDisconnect,
    /* xDestroy    */ 0,
    /* xOpen       */ vec_eachOpen,
    /* xClose      */ vec_eachClose,
    /* xFilter     */ vec_eachFilter,
    /* xNext       */ vec_eachNext,
    /* xEof        */ vec_eachEof,
    /* xColumn     */ vec_eachColumn,
    /* xRowid      */ vec_eachRowid,
    /* xUpdate     */ 0,
    /* xBegin      */ 0,
    /* xSync       */ 0,
    /* xCommit     */ 0,
    /* xRollback   */ 0,
    /* xFindMethod */ 0,
    /* xRename     */ 0,
    /* xSavepoint  */ 0,
    /* xRelease    */ 0,
    /* xRollbackTo */ 0,
    /* xShadowName */ 0,
#if SQLITE_VERSION_NUMBER >= 3044000
    /* xIntegrity  */ 0
#endif
};

#pragma endregion

#pragma region vec_file_each table function

// Reads the standard ".fvecs" / ".bvecs" / ".ivecs" vector file formats
// (as used by the SIFT/ANN benchmark datasets): a sequence of records,
// each an int32 dimension count followed by that many little-endian
// elements (float32, uint8, or int32 respectively).

typedef struct vec_file_each_vtab vec_file_each_vtab;
struct vec_file_each_vtab {
  sqlite3_vtab base;
};

typedef struct vec_file_each_cursor vec_file_each_cursor;
struct vec_file_each_cursor {
  sqlite3_vtab_cursor base;
  FILE *file;
  i64 iRowid;
  i64 nRecords;
  i32 dimensions;
  size_t elementSize;
  int isFloat32;
  void *vector;
};

static int vec_file_eachConnect(sqlite3 *db, void *pAux, int argc,
                                const char *const *argv, sqlite3_vtab **ppVtab,
                                char **pzErr) {
  UNUSED_PARAMETER(pAux);
  UNUSED_PARAMETER(argc);
  UNUSED_PARAMETER(argv);
  UNUSED_PARAMETER(pzErr);
  vec_file_each_vtab *pNew;
  int rc;

  rc = sqlite3_declare_vtab(db, "CREATE TABLE x(vector, path hidden)");
#define VEC_FILE_EACH_COLUMN_VECTOR 0
#define VEC_FILE_EACH_COLUMN_PATH 1
  if (rc == SQLITE_OK) {
    pNew = sqlite3_malloc(sizeof(*pNew));
    *ppVtab = (sqlite3_vtab *)pNew;
    if (pNew == 0)
      return SQLITE_NOMEM;
    memset(pNew, 0, sizeof(*pNew));
  }
  return rc;
}

static int vec_file_eachDisconnect(sqlite3_vtab *pVtab) {
  sqlite3_free(pVtab);
  return SQLITE_OK;
}

static int vec_file_eachOpen(sqlite3_vtab *p, sqlite3_vtab_cursor **ppCursor) {
  UNUSED_PARAMETER(p);
  vec_file_each_cursor *pCur;
  pCur = sqlite3_malloc(sizeof(*pCur));
  if (pCur == 0)
    return SQLITE_NOMEM;
  memset(pCur, 0, sizeof(*pCur));
  *ppCursor = &pCur->base;
  return SQLITE_OK;
}

static int vec_file_eachClose(sqlite3_vtab_cursor *cur) {
  vec_file_each_cursor *pCur = (vec_file_each_cursor *)cur;
  if (pCur->file) {
    fclose(pCur->file);
  }
  sqlite3_free(pCur->vector);
  sqlite3_free(pCur);
  return SQLITE_OK;
}

static int vec_file_eachBestIndex(sqlite3_vtab *pVTab,
                                  sqlite3_index_info *pIdxInfo) {
  UNUSED_PARAMETER(pVTab);
  int hasPath = 0;
  for (int i = 0; i < pIdxInfo->nConstraint; i++) {
    const struct sqlite3_index_constraint *pCons = &pIdxInfo->aConstraint[i];
    if (pCons->iColumn == VEC_FILE_EACH_COLUMN_PATH &&
        pCons->op == SQLITE_INDEX_CONSTRAINT_EQ && pCons->usable) {
      hasPath = 1;
      pIdxInfo->aConstraintUsage[i].argvIndex = 1;
      pIdxInfo->aConstraintUsage[i].omit = 1;
    }
  }
  if (!hasPath) {
    return SQLITE_CONSTRAINT;
  }
  pIdxInfo->estimatedCost = (double)100000;
  pIdxInfo->estimatedRows = 100000;
  return SQLITE_OK;
}

static void vec_file_each_set_error(vec_file_each_cursor *pCur,
                                    const char *fmt, const char *arg) {
  sqlite3_free(pCur->base.pVtab->zErrMsg);
  pCur->base.pVtab->zErrMsg = sqlite3_mprintf(fmt, arg);
}

// Read the record under the cursor's file position into pCur->vector.
// Returns SQLITE_OK, SQLITE_DONE at a clean record boundary, or
// SQLITE_ERROR (with zErrMsg set) on a malformed file.
static int vec_file_each_read_record(vec_file_each_cursor *pCur) {
  i32 dim;
  if (fread(&dim, sizeof(i32), 1, pCur->file) != 1) {
    if (feof(pCur->file)) {
      return SQLITE_DONE;
    }
    vec_file_each_set_error(pCur, "error reading vector file: %s",
                            strerror(errno));
    return SQLITE_ERROR;
  }
  if (dim != pCur->dimensions) {
    sqlite3_free(pCur->base.pVtab->zErrMsg);
    pCur->base.pVtab->zErrMsg = sqlite3_mprintf(
        "vector file record %lld has dimension %d, expected %d",
        (long long)pCur->iRowid, dim, pCur->dimensions);
    return SQLITE_ERROR;
  }
  size_t n = (size_t)pCur->dimensions * pCur->elementSize;
  if (n > 0 && fread(pCur->vector, 1, n, pCur->file) != n) {
    sqlite3_free(pCur->base.pVtab->zErrMsg);
    pCur->base.pVtab->zErrMsg = sqlite3_mprintf(
        "truncated record in vector file at record %lld",
        (long long)pCur->iRowid);
    return SQLITE_ERROR;
  }
  return SQLITE_OK;
}

static int vec_file_eachFilter(sqlite3_vtab_cursor *pVtabCursor, int idxNum,
                               const char *idxStr, int argc,
                               sqlite3_value **argv) {
  UNUSED_PARAMETER(idxNum);
  UNUSED_PARAMETER(idxStr);
  assert(argc == 1);
  vec_file_each_cursor *pCur = (vec_file_each_cursor *)pVtabCursor;

  if (pCur->file) {
    fclose(pCur->file);
    pCur->file = NULL;
  }
  sqlite3_free(pCur->vector);
  pCur->vector = NULL;
  pCur->iRowid = 0;
  pCur->nRecords = 0;

  const char *path = (const char *)sqlite3_value_text(argv[0]);
  if (!path) {
    vec_file_each_set_error(pCur, "vec_file_each requires a file path, got %s",
                            "NULL or non-text value");
    return SQLITE_ERROR;
  }

  size_t pathLen = strlen(path);
  if (pathLen > 6 && strcmp(path + pathLen - 6, ".fvecs") == 0) {
    pCur->elementSize = sizeof(f32);
    pCur->isFloat32 = 1;
  } else if (pathLen > 6 && strcmp(path + pathLen - 6, ".bvecs") == 0) {
    pCur->elementSize = sizeof(u8);
    pCur->isFloat32 = 0;
  } else if (pathLen > 6 && strcmp(path + pathLen - 6, ".ivecs") == 0) {
    pCur->elementSize = sizeof(i32);
    pCur->isFloat32 = 0;
  } else {
    sqlite3_free(pCur->base.pVtab->zErrMsg);
    pCur->base.pVtab->zErrMsg = sqlite3_mprintf(
        "unsupported vector file \"%s\": extension must be .fvecs, .bvecs, or .ivecs",
        path);
    return SQLITE_ERROR;
  }

  pCur->file = fopen(path, "rb");
  if (!pCur->file) {
    sqlite3_free(pCur->base.pVtab->zErrMsg);
    pCur->base.pVtab->zErrMsg =
        sqlite3_mprintf("could not open vector file \"%s\": %s", path,
                        strerror(errno));
    return SQLITE_ERROR;
  }

  if (fseek(pCur->file, 0, SEEK_END) != 0) {
    vec_file_each_set_error(pCur, "could not seek in vector file: %s",
                            strerror(errno));
    return SQLITE_ERROR;
  }
  long fileSize = ftell(pCur->file);
  if (fileSize < 0) {
    vec_file_each_set_error(pCur, "could not measure vector file: %s",
                            strerror(errno));
    return SQLITE_ERROR;
  }
  if (fseek(pCur->file, 0, SEEK_SET) != 0) {
    vec_file_each_set_error(pCur, "could not seek in vector file: %s",
                            strerror(errno));
    return SQLITE_ERROR;
  }
  if (fileSize == 0) {
    return SQLITE_OK;
  }
  if (fileSize < 4) {
    sqlite3_free(pCur->base.pVtab->zErrMsg);
    pCur->base.pVtab->zErrMsg = sqlite3_mprintf(
        "vector file \"%s\" is truncated: smaller than one record header", path);
    return SQLITE_ERROR;
  }

  i32 dim;
  if (fread(&dim, sizeof(i32), 1, pCur->file) != 1) {
    vec_file_each_set_error(pCur, "error reading vector file: %s",
                            strerror(errno));
    return SQLITE_ERROR;
  }
  if (dim <= 0) {
    sqlite3_free(pCur->base.pVtab->zErrMsg);
    pCur->base.pVtab->zErrMsg = sqlite3_mprintf(
        "vector file \"%s\" has invalid dimension %d", path, dim);
    return SQLITE_ERROR;
  }
  pCur->dimensions = dim;

  i64 recordSize = 4 + (i64)dim * (i64)pCur->elementSize;
  if (fileSize % recordSize != 0) {
    sqlite3_free(pCur->base.pVtab->zErrMsg);
    pCur->base.pVtab->zErrMsg = sqlite3_mprintf(
        "vector file \"%s\" is truncated: size %lld is not a multiple of the "
        "%lld-byte record size",
        path, (long long)fileSize, (long long)recordSize);
    return SQLITE_ERROR;
  }
  pCur->nRecords = fileSize / recordSize;

  pCur->vector = sqlite3_malloc64((i64)dim * (i64)pCur->elementSize);
  if (!pCur->vector) {
    return SQLITE_NOMEM;
  }
  // The first record's header was already consumed above.
  size_t n = (size_t)dim * pCur->elementSize;
  if (n > 0 && fread(pCur->vector, 1, n, pCur->file) != n) {
    vec_file_each_set_error(pCur, "truncated record in vector file at record %s",
                            "0");
    return SQLITE_ERROR;
  }
  return SQLITE_OK;
}

static int vec_file_eachRowid(sqlite3_vtab_cursor *cur, sqlite_int64 *pRowid) {
  vec_file_each_cursor *pCur = (vec_file_each_cursor *)cur;
  *pRowid = pCur->iRowid;
  return SQLITE_OK;
}

static int vec_file_eachEof(sqlite3_vtab_cursor *cur) {
  vec_file_each_cursor *pCur = (vec_file_each_cursor *)cur;
  return pCur->iRowid >= pCur->nRecords;
}

static int vec_file_eachNext(sqlite3_vtab_cursor *cur) {
  vec_file_each_cursor *pCur = (vec_file_each_cursor *)cur;
  pCur->iRowid++;
  if (pCur->iRowid >= pCur->nRecords) {
    return SQLITE_OK;
  }
  return vec_file_each_read_record(pCur);
}

static int vec_file_eachColumn(sqlite3_vtab_cursor *cur,
                               sqlite3_context *context, int i) {
  vec_file_each_cursor *pCur = (vec_file_each_cursor *)cur;
  if (i == VEC_FILE_EACH_COLUMN_VECTOR) {
    sqlite3_result_blob(context, pCur->vector,
                        (int)((size_t)pCur->dimensions * pCur->elementSize),
                        SQLITE_TRANSIENT);
    if (pCur->isFloat32) {
      sqlite3_result_subtype(context, SQLITE_VEC_ELEMENT_TYPE_FLOAT32);
    }
  }
  return SQLITE_OK;
}

static sqlite3_module vec_file_eachModule = {
    /* iVersion    */ 0,
    /* xCreate     */ 0,
    /* xConnect    */ vec_file_eachConnect,
    /* xBestIndex  */ vec_file_eachBestIndex,
    /* xDisconnect */ vec_file_eachDisconnect,
    /* xDestroy    */ 0,
    /* xOpen       */ vec_file_eachOpen,
    /* xClose      */ vec_file_eachClose,
    /* xFilter     */ vec_file_eachFilter,
    /* xNext       */ vec_file_eachNext,
    /* xEof        */ vec_file_eachEof,
    /* xColumn     */ vec_file_eachColumn,
    /* xRowid      */ vec_file_eachRowid,
    /* xUpdate     */ 0,
    /* xBegin      */ 0,
    /* xSync       */ 0,
    /* xCommit     */ 0,
    /* xRollback   */ 0,
    /* xFindMethod */ 0,
    /* xRename     */ 0,
    /* xSavepoint  */ 0,
    /* xRelease    */ 0,
    /* xRollbackTo */ 0,
    /* xShadowName */ 0,
#if SQLITE_VERSION_NUMBER >= 3044000
    /* xIntegrity  */ 0
#endif
};

#pragma endregion

#include "sqlite-vec-sparse.c"



#pragma region vec0 virtual table

#define VEC0_COLUMN_ID 0
#define VEC0_COLUMN_USERN_START 1
#define VEC0_COLUMN_OFFSET_COMMAND 1
#define VEC0_COLUMN_OFFSET_DISTANCE 2
#define VEC0_COLUMN_OFFSET_K 3
#define VEC0_COLUMN_OFFSET_MMR_LAMBDA 4

#define VEC0_SHADOW_INFO_NAME "\"%w\".\"%w_info\""

#define VEC0_SHADOW_CHUNKS_NAME "\"%w\".\"%w_chunks\""
/// 1) schema, 2) original vtab table name
#define VEC0_SHADOW_CHUNKS_CREATE                                              \
  "CREATE TABLE " VEC0_SHADOW_CHUNKS_NAME "("                                  \
  "chunk_id INTEGER PRIMARY KEY AUTOINCREMENT,"                                \
  "size INTEGER NOT NULL,"                                                     \
  "validity BLOB NOT NULL,"                                                    \
  "rowids BLOB NOT NULL"                                                       \
  ");"

#define VEC0_SHADOW_ROWIDS_NAME "\"%w\".\"%w_rowids\""
/// 1) schema, 2) original vtab table name
#define VEC0_SHADOW_ROWIDS_CREATE_BASIC                                        \
  "CREATE TABLE " VEC0_SHADOW_ROWIDS_NAME "("                                  \
  "rowid INTEGER PRIMARY KEY AUTOINCREMENT,"                                   \
  "id,"                                                                        \
  "chunk_id INTEGER,"                                                          \
  "chunk_offset INTEGER"                                                       \
  ");"

// vec0 tables with a text primary keys are still backed by int64 primary keys,
// since a fixed-length rowid is required for vec0 chunks. But we add a new 'id
// text unique' column to emulate a text primary key interface.
#define VEC0_SHADOW_ROWIDS_CREATE_PK_TEXT                                      \
  "CREATE TABLE " VEC0_SHADOW_ROWIDS_NAME "("                                  \
  "rowid INTEGER PRIMARY KEY AUTOINCREMENT,"                                   \
  "id TEXT UNIQUE NOT NULL,"                                                   \
  "chunk_id INTEGER,"                                                          \
  "chunk_offset INTEGER"                                                       \
  ");"

/// 1) schema, 2) original vtab table name
#define VEC0_SHADOW_VECTOR_N_NAME "\"%w\".\"%w_vector_chunks%02d\""

/// 1) schema, 2) original vtab table name
//
// IMPORTANT: "rowid" is declared as PRIMARY KEY but WITHOUT the INTEGER type.
// This means it is NOT a true SQLite rowid alias — the user-defined "rowid"
// column and the internal SQLite rowid (_rowid_) are two separate values.
// When inserting, both must be set explicitly to keep them in sync. See the
// _rowid_ bindings in vec0_new_chunk() and the explanation in
// SHADOW_TABLE_ROWID_QUIRK below.
#define VEC0_SHADOW_VECTOR_N_CREATE                                            \
  "CREATE TABLE " VEC0_SHADOW_VECTOR_N_NAME "("                                \
  "rowid PRIMARY KEY,"                                                         \
  "vectors BLOB NOT NULL"                                                      \
  ");"

#define VEC0_SHADOW_AUXILIARY_NAME "\"%w\".\"%w_auxiliary\""

#define VEC0_SHADOW_METADATA_N_NAME "\"%w\".\"%w_metadatachunks%02d\""
#define VEC0_SHADOW_VECTORS_N_NAME "\"%w\".\"%w_vectors%02d\""
#define VEC0_SHADOW_DISKANN_NODES_N_NAME "\"%w\".\"%w_diskann_nodes%02d\""
#define VEC0_SHADOW_DISKANN_BUFFER_N_NAME "\"%w\".\"%w_diskann_buffer%02d\""
#define VEC0_SHADOW_METADATA_TEXT_DATA_NAME "\"%w\".\"%w_metadatatext%02d\""

#define VEC_INTERAL_ERROR "Internal sqlite-vec error: "
#define REPORT_URL "https://github.com/asg017/sqlite-vec/issues/new"

typedef struct vec0_vtab vec0_vtab;

#define VEC0_MAX_VECTOR_COLUMNS   16
#define VEC0_MAX_PARTITION_COLUMNS 4
#define VEC0_MAX_AUXILIARY_COLUMNS 16
#define VEC0_MAX_METADATA_COLUMNS 16

#define SQLITE_VEC_VEC0_MAX_DIMENSIONS 8192
#define VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH 16
#define VEC0_METADATA_TEXT_VIEW_DATA_LENGTH 12

typedef enum {
  // vector column, ie "contents_embedding float[1024]"
  SQLITE_VEC0_USER_COLUMN_KIND_VECTOR = 1,

  // partition key column, ie "user_id integer partition key"
  SQLITE_VEC0_USER_COLUMN_KIND_PARTITION = 2,

  //
  SQLITE_VEC0_USER_COLUMN_KIND_AUXILIARY = 3,

  // metadata column that can be filtered, ie "genre text"
  SQLITE_VEC0_USER_COLUMN_KIND_METADATA = 4,
} vec0_user_column_kind;

struct vec0_vtab {
  sqlite3_vtab base;

  // the SQLite connection of the host database
  sqlite3 *db;

  // True if the primary key of the vec0 table has a column type TEXT.
  // Will change the schema of the _rowids table, and insert/query logic.
  int pkIsText;

  // True if the hidden command column (named after the table) exists.
  // Tables created before v0.1.10 or without _info table don't have it.
  int hasCommandColumn;
  // Only trust bounds when the schema excludes unaware writers.
  bool zoneMaps;
  int exact_columns;

  // number of defined vector columns.
  int numVectorColumns;

  // number of defined PARTITION KEY columns.
  int numPartitionColumns;

  // number of defined auxiliary columns
  int numAuxiliaryColumns;

  // Storage provider for the auxiliary columns (storage=<name>), or NULL to
  // use the _auxiliary shadow table. See sqlite3_vec_storage_methods.
  const sqlite3_vec_storage_methods *storage;
  sqlite3_vec_storage *storageHandle;

  // number of defined metadata columns
  int numMetadataColumns;


  // Name of the schema the table exists on.
  // Must be freed with sqlite3_free()
  char *schemaName;

  // Name of the table the table exists on.
  // Must be freed with sqlite3_free()
  char *tableName;

  // Name of the _rowids shadow table.
  // Must be freed with sqlite3_free()
  char *shadowRowidsName;

  // Name of the _chunks shadow table.
  // Must be freed with sqlite3_free()
  char *shadowChunksName;

  // contains enum vec0_user_column_kind values for up to
  // numVectorColumns + numPartitionColumns entries
  vec0_user_column_kind user_column_kinds[VEC0_MAX_VECTOR_COLUMNS + VEC0_MAX_PARTITION_COLUMNS + VEC0_MAX_AUXILIARY_COLUMNS + VEC0_MAX_METADATA_COLUMNS];

  uint8_t user_column_idxs[VEC0_MAX_VECTOR_COLUMNS + VEC0_MAX_PARTITION_COLUMNS + VEC0_MAX_AUXILIARY_COLUMNS + VEC0_MAX_METADATA_COLUMNS];


  // Name of all the vector chunk shadow tables.
  // Ex '_vector_chunks00'
  // Only the first numVectorColumns entries will be available.
  // The first numVectorColumns entries must be freed with sqlite3_free()
  char *shadowVectorChunksNames[VEC0_MAX_VECTOR_COLUMNS];

#if SQLITE_VEC_ENABLE_RESCORE
  // Name of all rescore chunk shadow tables, ie `_rescore_chunks00`
  // Only populated for vector columns with rescore enabled.
  // Must be freed with sqlite3_free()
  char *shadowRescoreChunksNames[VEC0_MAX_VECTOR_COLUMNS];

  // Name of all rescore vector shadow tables, ie `_rescore_vectors00`
  // Rowid-keyed table for fast random-access float vector reads during rescore.
  // Only populated for vector columns with rescore enabled.
  // Must be freed with sqlite3_free()
  char *shadowRescoreVectorsNames[VEC0_MAX_VECTOR_COLUMNS];
#endif

  // Name of all metadata chunk shadow tables, ie `_metadatachunks00`
  // Only the first numMetadataColumns entries will be available.
  // The first numMetadataColumns entries must be freed with sqlite3_free()
  char *shadowMetadataChunksNames[VEC0_MAX_METADATA_COLUMNS];

  struct VectorColumnDefinition vector_columns[VEC0_MAX_VECTOR_COLUMNS];
  struct Vec0PartitionColumnDefinition paritition_columns[VEC0_MAX_PARTITION_COLUMNS];
  struct Vec0AuxiliaryColumnDefinition auxiliary_columns[VEC0_MAX_AUXILIARY_COLUMNS];
  struct Vec0MetadataColumnDefinition metadata_columns[VEC0_MAX_METADATA_COLUMNS];

  int chunk_size;

#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  // IVF cached state per vector column
  struct IvfWriteBuffer *ivfBuffer;
  unsigned ivfBufferGeneration;
  int ivfFlushing;
  char *shadowIvfCellsNames[VEC0_MAX_VECTOR_COLUMNS];   // table name for blob_open
  sqlite3_stmt *stmtIvfCellMeta[VEC0_MAX_VECTOR_COLUMNS]; // find cells with space
  sqlite3_stmt *stmtIvfCellWrite[VEC0_MAX_VECTOR_COLUMNS]; // flush packed cell
  sqlite3_stmt *stmtIvfRowidMapInsert[VEC0_MAX_VECTOR_COLUMNS]; // INSERT INTO rowid_map(rowid,cell_id,slot) VALUES(?,?,?)
  sqlite3_stmt *stmtIvfRowidMapLookup[VEC0_MAX_VECTOR_COLUMNS]; // SELECT cell_id,slot FROM rowid_map WHERE rowid=?
  sqlite3_stmt *stmtIvfRowidMapDelete[VEC0_MAX_VECTOR_COLUMNS]; // DELETE FROM rowid_map WHERE rowid=?
  sqlite3_stmt *stmtIvfCentroidsAll[VEC0_MAX_VECTOR_COLUMNS];   // SELECT centroid_id,centroid FROM centroids
  sqlite3_stmt *stmtIvfVectorsRead[VEC0_MAX_VECTOR_COLUMNS];    // SELECT vector FROM ivf_vectors WHERE rowid=?
#endif

  // select latest chunk from _chunks, getting chunk_id
  sqlite3_stmt *stmtLatestChunk;

  /**
   * Statement to insert a row into the _rowids table, with a rowid.
   * Parameters:
   *    1: int64, rowid to insert
   * Result columns: none
   * SQL: "INSERT INTO _rowids(rowid) VALUES (?)"
   *
   * Must be cleaned up with sqlite3_finalize().
   */
  sqlite3_stmt *stmtRowidsInsertRowid;

  /**
   * Statement to insert a row into the _rowids table, with an id.
   * The id column isn't a tradition primary key, but instead a unique
   * column to handle "text primary key" vec0 tables. The true int64 rowid
   * can be retrieved after inserting with sqlite3_last_rowid().
   *
   * Parameters:
   *    1: text or null, id to insert
   * Result columns: none
   *
   * Must be cleaned up with sqlite3_finalize().
   */
  sqlite3_stmt *stmtRowidsInsertId;

  /**
   * Statement to update the "position" columns chunk_id and chunk_offset for
   * a given _rowids row. Used when the "next available" chunk position is found
   * for a vector.
   *
   * Parameters:
   *    1: int64, chunk_id value
   *    2: int64, chunk_offset value
   *    3: int64, rowid value
   * Result columns: none
   *
   * Must be cleaned up with sqlite3_finalize().
   */
  sqlite3_stmt *stmtRowidsUpdatePosition;

  /**
   * Statement to quickly find the chunk_id + chunk_offset of a given row.
   * Parameters:
   *  1: rowid of the row/vector to lookup
   * Result columns:
   *  0: chunk_id (i64)
   *  1: chunk_offset (i64)
   * SQL: "SELECT id, chunk_id, chunk_offset FROM _rowids WHERE rowid = ?""
   *
   * Must be cleaned up with sqlite3_finalize().
   */
  sqlite3_stmt *stmtRowidsGetChunkPosition;

  sqlite3_stmt *stmtZoneMapRead;
  sqlite3_stmt *stmtZoneMapWrite;

  // === DiskANN additions ===
#if SQLITE_VEC_ENABLE_DISKANN
  // Shadow table names for DiskANN, per vector column
  // e.g., "{schema}"."{table}_vectors{00..15}"
  char *shadowVectorsNames[VEC0_MAX_VECTOR_COLUMNS];

  // e.g., "{schema}"."{table}_diskann_nodes{00..15}"
  char *shadowDiskannNodesNames[VEC0_MAX_VECTOR_COLUMNS];

  // Prepared statements for DiskANN operations (per vector column)
  // These will be lazily prepared on first use.
  sqlite3_stmt *stmtDiskannNodeRead[VEC0_MAX_VECTOR_COLUMNS];
  sqlite3_stmt *stmtDiskannNodeWrite[VEC0_MAX_VECTOR_COLUMNS];
  sqlite3_stmt *stmtDiskannNodeInsert[VEC0_MAX_VECTOR_COLUMNS];
  sqlite3_stmt *stmtVectorsRead[VEC0_MAX_VECTOR_COLUMNS];
  sqlite3_stmt *stmtVectorsInsert[VEC0_MAX_VECTOR_COLUMNS];
#endif
#if SQLITE_VEC_ENABLE_HNSW
  // Prepared statements for HNSW operations (per vector column), lazily
  // prepared on first use.
  sqlite3_stmt *stmtHnswNodeRead[VEC0_MAX_VECTOR_COLUMNS];
  sqlite3_stmt *stmtHnswNodeInsert[VEC0_MAX_VECTOR_COLUMNS];
  sqlite3_stmt *stmtHnswEdgesRead[VEC0_MAX_VECTOR_COLUMNS];
  sqlite3_stmt *stmtHnswEdgesWrite[VEC0_MAX_VECTOR_COLUMNS];
  sqlite3_stmt *stmtHnswEntry[VEC0_MAX_VECTOR_COLUMNS];
  // Per-connection vector/edge cache (sqlite-vec-hnsw.c), per vector column.
  struct HnswCache *hnswCache[VEC0_MAX_VECTOR_COLUMNS];
#endif
  struct Vec0FlatWrite *flatWrites[VEC0_MAX_VECTOR_COLUMNS];
  unsigned flatWriteGeneration;
  int flatFlushing;
};

static int vec0_flat_flush(vec0_vtab *p);
static void vec0_flat_clear(vec0_vtab *p);

#if SQLITE_VEC_ENABLE_RESCORE
// Forward declarations for rescore functions (defined in sqlite-vec-rescore.c,
// included later after all helpers they depend on are defined).
static int rescore_create_tables(vec0_vtab *p, sqlite3 *db, char **pzErr);
static int rescore_drop_tables(vec0_vtab *p);
static int rescore_new_chunk(vec0_vtab *p, i64 chunk_rowid);
static int rescore_on_insert(vec0_vtab *p, i64 chunk_rowid, i64 chunk_offset,
                             i64 rowid, void *vectorDatas[]);
static int rescore_on_delete(vec0_vtab *p, i64 chunk_id, u64 chunk_offset, i64 rowid);
static int rescore_delete_chunk(vec0_vtab *p, i64 chunk_id);
#endif

/**
 * Whether vector column i keeps its vectors in _vector_chunksNN: flat
 * columns, unless a storage provider holds the table's vectors.
 */
static int vec0_column_in_chunks(vec0_vtab *p, int i) {
  return p->vector_columns[i].index_type == VEC0_INDEX_TYPE_FLAT && !p->storage;
}

/**
 * Report a storage provider failure as the vtab's error message.
 */
static int vec0_storage_error(vec0_vtab *p, int rc) {
  if (rc == SQLITE_OK) return rc;
  const char *msg = p->storage->xErrmsg ? p->storage->xErrmsg(p->storageHandle) : NULL;
  vtab_set_error(&p->base, "vec0 storage: %s", msg ? msg : sqlite3_errstr(rc));
  return rc;
}

/**
 * @brief Finalize all the sqlite3_stmt members in a vec0_vtab.
 *
 * @param p vec0_vtab pointer
 */
void vec0_free_resources(vec0_vtab *p) {
  sqlite3_finalize(p->stmtLatestChunk);
  p->stmtLatestChunk = NULL;
  sqlite3_finalize(p->stmtRowidsInsertRowid);
  p->stmtRowidsInsertRowid = NULL;
  sqlite3_finalize(p->stmtRowidsInsertId);
  p->stmtRowidsInsertId = NULL;
  sqlite3_finalize(p->stmtRowidsUpdatePosition);
  p->stmtRowidsUpdatePosition = NULL;
  sqlite3_finalize(p->stmtRowidsGetChunkPosition);
  p->stmtRowidsGetChunkPosition = NULL;
  sqlite3_finalize(p->stmtZoneMapRead);
  p->stmtZoneMapRead = NULL;
  sqlite3_finalize(p->stmtZoneMapWrite);
  p->stmtZoneMapWrite = NULL;

#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  for (int i = 0; i < VEC0_MAX_VECTOR_COLUMNS; i++) {
    sqlite3_finalize(p->stmtIvfCellMeta[i]); p->stmtIvfCellMeta[i] = NULL;
    sqlite3_finalize(p->stmtIvfCellWrite[i]); p->stmtIvfCellWrite[i] = NULL;
    sqlite3_finalize(p->stmtIvfRowidMapInsert[i]); p->stmtIvfRowidMapInsert[i] = NULL;
    sqlite3_finalize(p->stmtIvfRowidMapLookup[i]); p->stmtIvfRowidMapLookup[i] = NULL;
    sqlite3_finalize(p->stmtIvfRowidMapDelete[i]); p->stmtIvfRowidMapDelete[i] = NULL;
    sqlite3_finalize(p->stmtIvfCentroidsAll[i]); p->stmtIvfCentroidsAll[i] = NULL;
    sqlite3_finalize(p->stmtIvfVectorsRead[i]); p->stmtIvfVectorsRead[i] = NULL;
  }
#endif
#if SQLITE_VEC_ENABLE_DISKANN
  for (int i = 0; i < VEC0_MAX_VECTOR_COLUMNS; i++) {
    sqlite3_finalize(p->stmtDiskannNodeRead[i]); p->stmtDiskannNodeRead[i] = NULL;
    sqlite3_finalize(p->stmtDiskannNodeWrite[i]); p->stmtDiskannNodeWrite[i] = NULL;
    sqlite3_finalize(p->stmtDiskannNodeInsert[i]); p->stmtDiskannNodeInsert[i] = NULL;
    sqlite3_finalize(p->stmtVectorsRead[i]); p->stmtVectorsRead[i] = NULL;
    sqlite3_finalize(p->stmtVectorsInsert[i]); p->stmtVectorsInsert[i] = NULL;
  }
#endif
#if SQLITE_VEC_ENABLE_HNSW
  for (int i = 0; i < VEC0_MAX_VECTOR_COLUMNS; i++) {
    sqlite3_finalize(p->stmtHnswNodeRead[i]); p->stmtHnswNodeRead[i] = NULL;
    sqlite3_finalize(p->stmtHnswNodeInsert[i]); p->stmtHnswNodeInsert[i] = NULL;
    sqlite3_finalize(p->stmtHnswEdgesRead[i]); p->stmtHnswEdgesRead[i] = NULL;
    sqlite3_finalize(p->stmtHnswEdgesWrite[i]); p->stmtHnswEdgesWrite[i] = NULL;
    sqlite3_finalize(p->stmtHnswEntry[i]); p->stmtHnswEntry[i] = NULL;
  }
#endif
}

/**
 * @brief Free all memory and sqlite3_stmt members of a vec0_vtab
 *
 * @param p vec0_vtab pointer
 */
#if SQLITE_VEC_ENABLE_HNSW
static void hnsw_cache_free_all(vec0_vtab *p);  // sqlite-vec-hnsw.c
#endif
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
static void ivf_buffer_clear(vec0_vtab *p);
#endif
void vec0_free(vec0_vtab *p) {
  vec0_free_resources(p);
  vec0_flat_clear(p);
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  ivf_buffer_clear(p);
#endif
  if (p->storage) {
    p->storage->xClose(p->storageHandle);
    p->storage = NULL;
    p->storageHandle = NULL;
  }
#if SQLITE_VEC_ENABLE_HNSW
  hnsw_cache_free_all(p);
#endif

  sqlite3_free(p->schemaName);
  p->schemaName = NULL;
  sqlite3_free(p->tableName);
  p->tableName = NULL;
  sqlite3_free(p->shadowChunksName);
  p->shadowChunksName = NULL;
  sqlite3_free(p->shadowRowidsName);
  p->shadowRowidsName = NULL;

  for (int i = 0; i < p->numVectorColumns; i++) {
    sqlite3_free(p->shadowVectorChunksNames[i]);
    p->shadowVectorChunksNames[i] = NULL;
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
    sqlite3_free(p->shadowIvfCellsNames[i]);
    p->shadowIvfCellsNames[i] = NULL;
#endif

#if SQLITE_VEC_ENABLE_RESCORE
    sqlite3_free(p->shadowRescoreChunksNames[i]);
    p->shadowRescoreChunksNames[i] = NULL;

    sqlite3_free(p->shadowRescoreVectorsNames[i]);
    p->shadowRescoreVectorsNames[i] = NULL;
#endif

#if SQLITE_VEC_ENABLE_DISKANN
    sqlite3_free(p->shadowVectorsNames[i]);
    p->shadowVectorsNames[i] = NULL;
    sqlite3_free(p->shadowDiskannNodesNames[i]);
    p->shadowDiskannNodesNames[i] = NULL;
#endif

    sqlite3_free(p->vector_columns[i].name);
    p->vector_columns[i].name = NULL;
  }

  for (int i = 0; i < p->numPartitionColumns; i++) {
    sqlite3_free(p->paritition_columns[i].name);
    p->paritition_columns[i].name = NULL;
  }

  for (int i = 0; i < p->numAuxiliaryColumns; i++) {
    sqlite3_free(p->auxiliary_columns[i].name);
    p->auxiliary_columns[i].name = NULL;
  }

  for (int i = 0; i < p->numMetadataColumns; i++) {
    sqlite3_free(p->metadata_columns[i].name);
    p->metadata_columns[i].name = NULL;
  }
}

#if SQLITE_VEC_ENABLE_DISKANN
#include "sqlite-vec-diskann.c"
#else
static int vec0_all_columns_diskann(vec0_vtab *p) { (void)p; return 0; }
#endif

int vec0_num_defined_user_columns(vec0_vtab *p) {
  return p->numVectorColumns + p->numPartitionColumns + p->numAuxiliaryColumns + p->numMetadataColumns;
}

/**
 * @brief Returns the index of the distance hidden column for the given vec0
 * table.
 *
 * @param p vec0 table
 * @return int
 */
int vec0_column_command_idx(vec0_vtab *p) {
  // Command column is the first hidden column (right after user columns)
  return VEC0_COLUMN_USERN_START + vec0_num_defined_user_columns(p);
}

int vec0_column_distance_idx(vec0_vtab *p) {
  int base = VEC0_COLUMN_USERN_START + vec0_num_defined_user_columns(p);
  return base + (p->hasCommandColumn ? 1 : 0);
}

int vec0_column_k_idx(vec0_vtab *p) {
  int base = VEC0_COLUMN_USERN_START + vec0_num_defined_user_columns(p);
  return base + (p->hasCommandColumn ? 2 : 1);
}

/**
 * Returns the column index for the hidden "mmr_lambda" column.
 */
int vec0_column_mmr_lambda_idx(vec0_vtab *p) {
  int base = VEC0_COLUMN_USERN_START + vec0_num_defined_user_columns(p);
  return base + (p->hasCommandColumn ? 3 : 2);
}

static int vec0_exact_rank_idx(vec0_vtab *p) {
  return vec0_column_mmr_lambda_idx(p) + 1;
}

static int vec0_exact_k_idx(vec0_vtab *p) { return vec0_exact_rank_idx(p) + 1; }

/**
 * Returns 1 if the given column-based index is a valid vector column,
 * 0 otherwise.
 */
int vec0_column_idx_is_vector(vec0_vtab *pVtab, int column_idx) {
  return column_idx >= VEC0_COLUMN_USERN_START &&
         column_idx <= (VEC0_COLUMN_USERN_START + vec0_num_defined_user_columns(pVtab) - 1) &&
         pVtab->user_column_kinds[column_idx - VEC0_COLUMN_USERN_START] == SQLITE_VEC0_USER_COLUMN_KIND_VECTOR;
}

/**
 * Returns the vector index of the given user column index.
 * ONLY call if validated with vec0_column_idx_is_vector before
 */
int vec0_column_idx_to_vector_idx(vec0_vtab *pVtab, int column_idx) {
  UNUSED_PARAMETER(pVtab);
  return pVtab->user_column_idxs[column_idx - VEC0_COLUMN_USERN_START];
}
/**
 * Returns 1 if the given column-based index is a "partition key" column,
 * 0 otherwise.
 */
int vec0_column_idx_is_partition(vec0_vtab *pVtab, int column_idx) {
  return column_idx >= VEC0_COLUMN_USERN_START &&
         column_idx <= (VEC0_COLUMN_USERN_START + vec0_num_defined_user_columns(pVtab) - 1) &&
         pVtab->user_column_kinds[column_idx - VEC0_COLUMN_USERN_START] == SQLITE_VEC0_USER_COLUMN_KIND_PARTITION;
}

/**
 * Returns the partition column index of the given user column index.
 * ONLY call if validated with vec0_column_idx_is_vector before
 */
int vec0_column_idx_to_partition_idx(vec0_vtab *pVtab, int column_idx) {
  UNUSED_PARAMETER(pVtab);
  return pVtab->user_column_idxs[column_idx - VEC0_COLUMN_USERN_START];
}

/**
 * Returns 1 if the given column-based index is a auxiliary column,
 * 0 otherwise.
 */
int vec0_column_idx_is_auxiliary(vec0_vtab *pVtab, int column_idx) {
  return column_idx >= VEC0_COLUMN_USERN_START &&
         column_idx <= (VEC0_COLUMN_USERN_START + vec0_num_defined_user_columns(pVtab) - 1) &&
         pVtab->user_column_kinds[column_idx - VEC0_COLUMN_USERN_START] == SQLITE_VEC0_USER_COLUMN_KIND_AUXILIARY;
}

/**
 * Returns the auxiliary column index of the given user column index.
 * ONLY call if validated with vec0_column_idx_to_partition_idx before
 */
int vec0_column_idx_to_auxiliary_idx(vec0_vtab *pVtab, int column_idx) {
  UNUSED_PARAMETER(pVtab);
  return pVtab->user_column_idxs[column_idx - VEC0_COLUMN_USERN_START];
}

/**
 * Returns 1 if the given column-based index is a metadata column,
 * 0 otherwise.
 */
int vec0_column_idx_is_metadata(vec0_vtab *pVtab, int column_idx) {
  return column_idx >= VEC0_COLUMN_USERN_START &&
         column_idx <= (VEC0_COLUMN_USERN_START + vec0_num_defined_user_columns(pVtab) - 1) &&
         pVtab->user_column_kinds[column_idx - VEC0_COLUMN_USERN_START] == SQLITE_VEC0_USER_COLUMN_KIND_METADATA;
}

/**
 * Returns the metadata column index of the given user column index.
 * ONLY call if validated with vec0_column_idx_is_metadata before
 */
int vec0_column_idx_to_metadata_idx(vec0_vtab *pVtab, int column_idx) {
  UNUSED_PARAMETER(pVtab);
  return pVtab->user_column_idxs[column_idx - VEC0_COLUMN_USERN_START];
}

/**
 * @brief Retrieve the chunk_id, chunk_offset, and possible "id" value
 * of a vec0_vtab row with the provided rowid
 *
 * @param p vec0_vtab
 * @param rowid the rowid of the row to query
 * @param id output, optional sqlite3_value to provide the id.
 *            Useful for text PK rows. Must be freed with sqlite3_value_free()
 * @param chunk_id output, the chunk_id the row belongs to
 * @param chunk_offset  output, the offset within the chunk the row belongs to
 * @return SQLITE_ROW on success, error code otherwise. SQLITE_EMPTY if row DNE
 */
int vec0_get_chunk_position(vec0_vtab *p, i64 rowid, sqlite3_value **id,
                            i64 *chunk_id, i64 *chunk_offset) {
  int rc;

  if (!p->stmtRowidsGetChunkPosition) {
    const char *zSql =
        sqlite3_mprintf("SELECT id, chunk_id, chunk_offset "
                        "FROM " VEC0_SHADOW_ROWIDS_NAME " WHERE rowid = ?",
                        p->schemaName, p->tableName);
    if (!zSql) {
      rc = SQLITE_NOMEM;
      goto cleanup;
    }
    rc = sqlite3_prepare_v2(p->db, zSql, -1, &p->stmtRowidsGetChunkPosition, 0);
    sqlite3_free((void *)zSql);
    if (rc != SQLITE_OK) {
      vtab_set_error(
          &p->base, VEC_INTERAL_ERROR
          "could not initialize 'rowids get chunk position' statement");
      goto cleanup;
    }
  }

  sqlite3_bind_int64(p->stmtRowidsGetChunkPosition, 1, rowid);
  rc = sqlite3_step(p->stmtRowidsGetChunkPosition);
  // special case: when no results, return SQLITE_EMPTY to convey "that chunk
  // position doesnt exist"
  if (rc == SQLITE_DONE) {
    rc = SQLITE_EMPTY;
    goto cleanup;
  }
  if (rc != SQLITE_ROW) {
    goto cleanup;
  }

  if (id) {
    sqlite3_value *value =
        sqlite3_column_value(p->stmtRowidsGetChunkPosition, 0);
    *id = sqlite3_value_dup(value);
    if (!*id) {
      rc = SQLITE_NOMEM;
      goto cleanup;
    }
  }

  if (chunk_id) {
    *chunk_id = sqlite3_column_int64(p->stmtRowidsGetChunkPosition, 1);
  }
  if (chunk_offset) {
    *chunk_offset = sqlite3_column_int64(p->stmtRowidsGetChunkPosition, 2);
  }

  rc = SQLITE_OK;

cleanup:
  sqlite3_reset(p->stmtRowidsGetChunkPosition);
  sqlite3_clear_bindings(p->stmtRowidsGetChunkPosition);
  return rc;
}

/**
 * @brief Return the id value from the _rowids table where _rowids.rowid =
 * rowid.
 *
 * @param pVtab: vec0 table to query
 * @param rowid: rowid of the row to query.
 * @param out: A dup'ed sqlite3_value of the id column. Might be null.
 *                         Must be cleaned up with sqlite3_value_free().
 * @returns SQLITE_OK on success, error code on failure
 */
int vec0_get_id_value_from_rowid(vec0_vtab *pVtab, i64 rowid,
                                 sqlite3_value **out) {
  // PERF: different strategy than get_chunk_position?
  return vec0_get_chunk_position((vec0_vtab *)pVtab, rowid, out, NULL, NULL);
}

int vec0_rowid_from_id(vec0_vtab *p, sqlite3_value *valueId, i64 *rowid) {
  sqlite3_stmt *stmt = NULL;
  int rc;
  char *zSql;
  zSql = sqlite3_mprintf("SELECT rowid"
                         " FROM " VEC0_SHADOW_ROWIDS_NAME " WHERE id = ?",
                         p->schemaName, p->tableName);
  if (!zSql) {
    rc = SQLITE_NOMEM;
    goto cleanup;
  }
  rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, NULL);
  sqlite3_free(zSql);
  if (rc != SQLITE_OK) {
    goto cleanup;
  }
  sqlite3_bind_value(stmt, 1, valueId);
  rc = sqlite3_step(stmt);
  if (rc == SQLITE_DONE) {
    rc = SQLITE_EMPTY;
    goto cleanup;
  }
  if (rc != SQLITE_ROW) {
    goto cleanup;
  }
  *rowid = sqlite3_column_int64(stmt, 0);
  rc = sqlite3_step(stmt);
  if (rc != SQLITE_DONE) {
    goto cleanup;
  }

  rc = SQLITE_OK;

cleanup:
  sqlite3_finalize(stmt);
  return rc;
}

#if COMPILER_SUPPORTS_VTAB_IN
/**
 * Read a `rowid in (...)` (or `id in (...)`) KNN argument, a literal list or a
 * subquery, into a sorted array of rowids for vec0_rowids_contains(). An id
 * the table does not have is skipped. The caller frees *out with
 * array_cleanup() and sqlite3_free(), also on error.
 */
static int vec0_rowids_in_collect(vec0_vtab *p, sqlite3_value *in, int exact,
                                  int singleton, struct Array **out) {
  sqlite3_value *item = in;
  struct Array *a = sqlite3_malloc(sizeof(*a));
  *out = a;
  if (!a) return SQLITE_NOMEM;
  memset(a, 0, sizeof(*a));
  int rc = array_init(a, sizeof(i64), 32);
  if (rc != SQLITE_OK) return rc;
  for (rc = singleton ? SQLITE_OK : sqlite3_vtab_in_first(in, &item);
       rc == SQLITE_OK && item;
       rc = singleton ? SQLITE_DONE : sqlite3_vtab_in_next(in, &item)) {
    // Exact membership must not coerce NULL or fractional IDs to a rowid.
    if (exact && sqlite3_value_type(item) == SQLITE_NULL)
      continue;
    if (exact && sqlite3_value_type(item) != SQLITE_INTEGER)
      return SQLITE_MISMATCH;
    i64 rowid;
    if (p->pkIsText) {
      rc = vec0_rowid_from_id(p, item, &rowid);
      if (rc == SQLITE_EMPTY) continue;
      if (rc != SQLITE_OK) return rc;
    } else {
      rowid = sqlite3_value_int64(item);
    }
    rc = array_append(a, &rowid);
    if (rc != SQLITE_OK) return rc;
  }
  if (rc != SQLITE_DONE) return rc;
  qsort(a->z, a->length, a->element_size, _cmp);
  return SQLITE_OK;
}
#endif

int vec0_result_id(vec0_vtab *p, sqlite3_context *context, i64 rowid) {
  if (!p->pkIsText) {
    sqlite3_result_int64(context, rowid);
    return SQLITE_OK;
  }
  sqlite3_value *valueId;
  int rc = vec0_get_id_value_from_rowid(p, rowid, &valueId);
  if (rc != SQLITE_OK) {
    return rc;
  }
  if (!valueId) {
    sqlite3_result_error_nomem(context);
  } else {
    sqlite3_result_value(context, valueId);
    sqlite3_value_free(valueId);
  }
  return SQLITE_OK;
}

/**
 * @brief
 *
 * @param pVtab: virtual table to query
 * @param rowid: row to lookup
 * @param vector_column_idx: which vector column to query
 * @param outVector: Output pointer to the vector buffer.
 *                    Must be sqlite3_free()'ed.
 * @param outVectorSize: Pointer to a int where the size of outVector
 *                       will be stored.
 * @return int SQLITE_OK on success.
 */
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
// Forward declaration — defined in sqlite-vec-ivf.c (included later)
static int ivf_get_vector_data(vec0_vtab *p, i64 rowid, int col_idx,
                                void **outVector, int *outVectorSize);
#endif
#if SQLITE_VEC_ENABLE_HNSW
// Forward declarations — defined in sqlite-vec-hnsw.c (included later)
static int hnsw_get_vector_data(vec0_vtab *p, i64 rowid, int col,
                                void **outVector, int *outVectorSize);
#endif

int vec0_get_vector_data(vec0_vtab *pVtab, i64 rowid, int vector_column_idx,
                         void **outVector, int *outVectorSize) {
  vec0_vtab *p = pVtab;
  int rc, brc;
  i64 chunk_id;
  i64 chunk_offset;
  assert((vector_column_idx >= 0) &&
         (vector_column_idx < pVtab->numVectorColumns));

  // Every index type registers its rows in _rowids, so a rowid with no
  // position there is no row, whichever table holds the column's vectors.
  rc = vec0_get_chunk_position(pVtab, rowid, NULL, &chunk_id, &chunk_offset);
  if (rc == SQLITE_EMPTY) {
    vtab_set_error(&pVtab->base, "Could not find a row with rowid %lld", rowid);
    return rc;
  }
  if (rc != SQLITE_OK) {
    return rc;
  }

  if (p->storage) {
    const void *data;
    int n;
    rc = vec0_storage_error(p, p->storage->xRead(p->storageHandle, rowid,
                                                 p->numAuxiliaryColumns + vector_column_idx,
                                                 &data, &n));
    if (rc != SQLITE_OK) return rc;
    if (!data || n != (int)vector_column_byte_size(p->vector_columns[vector_column_idx])) {
      vtab_set_error(&p->base, "vec0 storage: no vector for rowid %lld", rowid);
      return SQLITE_ERROR;
    }
    *outVector = sqlite3_malloc(n);
    if (!*outVector) return SQLITE_NOMEM;
    memcpy(*outVector, data, n);
    if (outVectorSize) *outVectorSize = n;
    return SQLITE_OK;
  }

#if SQLITE_VEC_ENABLE_DISKANN
  // DiskANN fast path: read from _vectors table
  if (p->vector_columns[vector_column_idx].index_type == VEC0_INDEX_TYPE_DISKANN) {
    void *vec = NULL;
    int vecSize;
    rc = diskann_vector_read(p, vector_column_idx, rowid, &vec, &vecSize);
    if (rc != SQLITE_OK) {
      vtab_set_error(&pVtab->base,
                     "Could not fetch vector data for %lld from DiskANN vectors table",
                     rowid);
      return SQLITE_ERROR;
    }
    *outVector = vec;
    if (outVectorSize) *outVectorSize = vecSize;
    return SQLITE_OK;
  }
#endif

#if SQLITE_VEC_ENABLE_HNSW
  if (p->vector_columns[vector_column_idx].index_type == VEC0_INDEX_TYPE_HNSW) {
    return hnsw_get_vector_data(p, rowid, vector_column_idx, outVector, outVectorSize);
  }
#endif

#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  // IVF-indexed columns store vectors in _ivf_cells, not _vector_chunks
  if (p->vector_columns[vector_column_idx].index_type == VEC0_INDEX_TYPE_IVF) {
    return ivf_get_vector_data(p, rowid, vector_column_idx, outVector, outVectorSize);
  }
#endif
  size_t size;
  void *buf = NULL;
  int blobOffset;
  sqlite3_blob *vectorBlob = NULL;

#if SQLITE_VEC_ENABLE_RESCORE
  // Rescore columns store float vectors in _rescore_vectors (rowid-keyed)
  if (p->vector_columns[vector_column_idx].index_type == VEC0_INDEX_TYPE_RESCORE) {
    size = vector_column_byte_size(p->vector_columns[vector_column_idx]);
    rc = sqlite3_blob_open(p->db, p->schemaName,
                           p->shadowRescoreVectorsNames[vector_column_idx],
                           "vector", rowid, 0, &vectorBlob);
    if (rc != SQLITE_OK) {
      vtab_set_error(&pVtab->base,
                     "Could not fetch vector data for %lld from rescore vectors",
                     rowid);
      rc = SQLITE_ERROR;
      goto cleanup;
    }
    buf = sqlite3_malloc(size);
    if (!buf) {
      rc = SQLITE_NOMEM;
      goto cleanup;
    }
    rc = sqlite3_blob_read(vectorBlob, buf, size, 0);
    if (rc != SQLITE_OK) {
      sqlite3_free(buf);
      buf = NULL;
      rc = SQLITE_ERROR;
      goto cleanup;
    }
    *outVector = buf;
    if (outVectorSize) {
      *outVectorSize = size;
    }
    rc = SQLITE_OK;
    goto cleanup;
  }
#endif /* SQLITE_VEC_ENABLE_RESCORE */

  rc = sqlite3_blob_open(p->db, p->schemaName,
                         p->shadowVectorChunksNames[vector_column_idx],
                         "vectors", chunk_id, 0, &vectorBlob);

  if (rc != SQLITE_OK) {
    vtab_set_error(&pVtab->base,
                   "Could not fetch vector data for %lld, opening blob failed",
                   rowid);
    rc = SQLITE_ERROR;
    goto cleanup;
  }

  size = vector_column_byte_size(pVtab->vector_columns[vector_column_idx]);
  blobOffset = chunk_offset * size;

  buf = sqlite3_malloc(size);
  if (!buf) {
    rc = SQLITE_NOMEM;
    goto cleanup;
  }

  rc = sqlite3_blob_read(vectorBlob, buf, size, blobOffset);
  if (rc != SQLITE_OK) {
    sqlite3_free(buf);
    buf = NULL;
    vtab_set_error(
        &pVtab->base,
        "Could not fetch vector data for %lld, reading from blob failed",
        rowid);
    rc = SQLITE_ERROR;
    goto cleanup;
  }

  *outVector = buf;
  if (outVectorSize) {
    *outVectorSize = size;
  }
  rc = SQLITE_OK;

cleanup:
  brc = sqlite3_blob_close(vectorBlob);
  if ((rc == SQLITE_OK) && (brc != SQLITE_OK)) {
    vtab_set_error(
        &p->base, VEC_INTERAL_ERROR
        "unknown error, could not close vector blob, please file an issue");
    return brc;
  }

  return rc;
}

/**
 * @brief Retrieve the sqlite3_value of the i'th partition value for the given row.
 *
 * @param pVtab - the vec0_vtab in questions
 * @param rowid - rowid of target row
 * @param partition_idx - which partition column to retrieve
 * @param outValue - output sqlite3_value
 * @return int - SQLITE_OK on success, otherwise error code
 */
int vec0_get_partition_value_for_rowid(vec0_vtab *pVtab, i64 rowid, int partition_idx, sqlite3_value ** outValue) {
  int rc;
  i64 chunk_id;
  i64 chunk_offset;
  rc = vec0_get_chunk_position(pVtab, rowid, NULL, &chunk_id, &chunk_offset);
  if(rc != SQLITE_OK) {
    return rc;
  }
  sqlite3_stmt * stmt = NULL;
  char * zSql = sqlite3_mprintf("SELECT partition%02d FROM " VEC0_SHADOW_CHUNKS_NAME " WHERE chunk_id = ?", partition_idx, pVtab->schemaName, pVtab->tableName);
  if(!zSql) {
    return SQLITE_NOMEM;
  }
  rc = sqlite3_prepare_v2(pVtab->db, zSql, -1, &stmt, NULL);
  sqlite3_free(zSql);
  if(rc != SQLITE_OK) {
    return rc;
  }
  sqlite3_bind_int64(stmt, 1, chunk_id);
  rc = sqlite3_step(stmt);
  if(rc != SQLITE_ROW) {
    rc = SQLITE_ERROR;
    goto done;
  }
  *outValue = sqlite3_value_dup(sqlite3_column_value(stmt, 0));
  if(!*outValue) {
    rc = SQLITE_NOMEM;
    goto done;
  }
  rc = SQLITE_OK;

  done:
    sqlite3_finalize(stmt);
    return rc;

}

/**
 * @brief Get the value of an auxiliary column for the given rowid
 *
 * @param pVtab vec0_vtab
 * @param rowid the rowid of the row to lookup
 * @param auxiliary_idx aux index of the column we care about
 * @param outValue Output sqlite3_value to store
 * @return int SQLITE_OK on success, error code otherwise
 */
int vec0_get_auxiliary_value_for_rowid(vec0_vtab *pVtab, i64 rowid, int auxiliary_idx, sqlite3_value ** outValue);

/**
 * Set auxiliary column auxiliary_idx of rowid as the result of context, from
 * the storage provider or the _auxiliary shadow table.
 */
static void vec0_result_auxiliary(vec0_vtab *pVtab, sqlite3_context *context,
                                  i64 rowid, int auxiliary_idx) {
  if (pVtab->storage) {
    int rc = pVtab->storage->xColumn(pVtab->storageHandle, rowid, auxiliary_idx, context);
    if (rc != SQLITE_OK) {
      const char *msg = pVtab->storage->xErrmsg ? pVtab->storage->xErrmsg(pVtab->storageHandle) : NULL;
      if (msg) sqlite3_result_error(context, msg, -1);
      else sqlite3_result_error_code(context, rc);
    }
    return;
  }
  sqlite3_value * v;
  int rc = vec0_get_auxiliary_value_for_rowid(pVtab, rowid, auxiliary_idx, &v);
  if(rc == SQLITE_OK) {
    sqlite3_result_value(context, v);
    sqlite3_value_free(v);
  }else {
    sqlite3_result_error_code(context, rc);
  }
}

int vec0_get_auxiliary_value_for_rowid(vec0_vtab *pVtab, i64 rowid, int auxiliary_idx, sqlite3_value ** outValue) {
  int rc;
  sqlite3_stmt * stmt = NULL;
  char * zSql = sqlite3_mprintf("SELECT value%02d FROM " VEC0_SHADOW_AUXILIARY_NAME " WHERE rowid = ?", auxiliary_idx, pVtab->schemaName, pVtab->tableName);
  if(!zSql) {
    return SQLITE_NOMEM;
  }
  rc = sqlite3_prepare_v2(pVtab->db, zSql, -1, &stmt, NULL);
  sqlite3_free(zSql);
  if(rc != SQLITE_OK) {
    return rc;
  }
  sqlite3_bind_int64(stmt, 1, rowid);
  rc = sqlite3_step(stmt);
  if(rc != SQLITE_ROW) {
    rc = SQLITE_ERROR;
    goto done;
  }
  *outValue = sqlite3_value_dup(sqlite3_column_value(stmt, 0));
  if(!*outValue) {
    rc = SQLITE_NOMEM;
    goto done;
  }
  rc = SQLITE_OK;

  done:
    sqlite3_finalize(stmt);
    return rc;
}

/**
 * @brief Result the given metadata value for the given row and metadata column index.
 * Will traverse the metadatachunksNN table with BLOB I/0 for the given rowid.
 *
 * @param p
 * @param rowid
 * @param metadata_idx
 * @param context
 * @return int
 */
int vec0_result_metadata_value_for_rowid(vec0_vtab *p, i64 rowid, int metadata_idx, sqlite3_context * context) {
  int rc;
  i64 chunk_id;
  i64 chunk_offset;
  rc = vec0_get_chunk_position(p, rowid, NULL, &chunk_id, &chunk_offset);
  if(rc != SQLITE_OK) {
    return rc;
  }
  sqlite3_blob * blobValue;
  rc = sqlite3_blob_open(p->db, p->schemaName, p->shadowMetadataChunksNames[metadata_idx], "data", chunk_id, 0, &blobValue);
  if(rc != SQLITE_OK) {
    return rc;
  }

  switch(p->metadata_columns[metadata_idx].kind) {
    case VEC0_METADATA_COLUMN_KIND_BOOLEAN: {
      u8 block;
      rc = sqlite3_blob_read(blobValue, &block, sizeof(block), chunk_offset / CHAR_BIT);
      if(rc != SQLITE_OK) {
        goto done;
      }
      int value = block >> ((chunk_offset % CHAR_BIT)) & 1;
      sqlite3_result_int(context, value);
      break;
    }
    case VEC0_METADATA_COLUMN_KIND_INTEGER: {
      i64 value;
      rc = sqlite3_blob_read(blobValue, &value, sizeof(value), chunk_offset * sizeof(i64));
      if(rc != SQLITE_OK) {
        goto done;
      }
      sqlite3_result_int64(context, value);
      break;
    }
    case VEC0_METADATA_COLUMN_KIND_FLOAT: {
      double value;
      rc = sqlite3_blob_read(blobValue, &value, sizeof(value), chunk_offset * sizeof(double));
      if(rc != SQLITE_OK) {
        goto done;
      }
      sqlite3_result_double(context, value);
      break;
    }
    case VEC0_METADATA_COLUMN_KIND_TEXT: {
      u8 view[VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH];
      rc = sqlite3_blob_read(blobValue, &view, VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH, chunk_offset * VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH);
      if(rc != SQLITE_OK) {
        goto done;
      }
      int length = ((int *)view)[0];
      if(length <= VEC0_METADATA_TEXT_VIEW_DATA_LENGTH) {
        sqlite3_result_text(context, (const char*) (view + 4), length, SQLITE_TRANSIENT);
      }
      else {
        sqlite3_stmt * stmt;
        const char * zSql = sqlite3_mprintf("SELECT data FROM " VEC0_SHADOW_METADATA_TEXT_DATA_NAME " WHERE rowid = ?", p->schemaName, p->tableName, metadata_idx);
        if(!zSql) {
          rc = SQLITE_ERROR;
          goto done;
        }
        rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, NULL);
        sqlite3_free((void *) zSql);
        if(rc != SQLITE_OK) {
          goto done;
        }
        sqlite3_bind_int64(stmt, 1, rowid);
        rc = sqlite3_step(stmt);
        if(rc != SQLITE_ROW) {
          sqlite3_finalize(stmt);
          rc = SQLITE_ERROR;
          goto done;
        }
        sqlite3_result_value(context, sqlite3_column_value(stmt, 0));
        sqlite3_finalize(stmt);
        rc = SQLITE_OK;
      }
      break;
    }
  }
  done:
    // blobValue is read-only, will not fail on close
    sqlite3_blob_close(blobValue);
    return rc;

}

int vec0_get_latest_chunk_rowid(vec0_vtab *p, i64 *chunk_rowid, sqlite3_value ** partitionKeyValues) {
  int rc;
  const char *zSql;
  // lazy initialize stmtLatestChunk when needed. May be cleared during xSync()
  if (!p->stmtLatestChunk) {
    if(p->numPartitionColumns > 0) {
      sqlite3_str * s = sqlite3_str_new(NULL);
      sqlite3_str_appendf(s, "SELECT max(rowid) FROM " VEC0_SHADOW_CHUNKS_NAME " WHERE ",
                           p->schemaName, p->tableName);

      for(int i = 0; i < p->numPartitionColumns; i++) {
        if(i != 0) {
          sqlite3_str_appendall(s, " AND ");
        }
        sqlite3_str_appendf(s, " partition%02d = ? ", i);
      }
      zSql = sqlite3_str_finish(s);
    }else {
      zSql = sqlite3_mprintf("SELECT max(rowid) FROM " VEC0_SHADOW_CHUNKS_NAME,
                           p->schemaName, p->tableName);
    }

    if (!zSql) {
      rc = SQLITE_NOMEM;
      goto cleanup;
    }
    rc = sqlite3_prepare_v2(p->db, zSql, -1, &p->stmtLatestChunk, 0);
    sqlite3_free((void *)zSql);
    if (rc != SQLITE_OK) {
      // IMP: V21406_05476
      vtab_set_error(&p->base, VEC_INTERAL_ERROR
                     "could not initialize 'latest chunk' statement");
      goto cleanup;
    }
  }

  for(int i = 0; i < p->numPartitionColumns; i++) {
    sqlite3_bind_value(p->stmtLatestChunk, i+1, (partitionKeyValues[i]));
  }

  rc = sqlite3_step(p->stmtLatestChunk);
  if (rc != SQLITE_ROW) {
    // IMP: V31559_15629
    vtab_set_error(&p->base, VEC_INTERAL_ERROR "Could not find latest chunk");
    rc = SQLITE_ERROR;
    goto cleanup;
  }
  if(sqlite3_column_type(p->stmtLatestChunk, 0) == SQLITE_NULL){
    rc = SQLITE_EMPTY;
    goto cleanup;
  }
  *chunk_rowid = sqlite3_column_int64(p->stmtLatestChunk, 0);
  rc = sqlite3_step(p->stmtLatestChunk);
  if (rc != SQLITE_DONE) {
    vtab_set_error(&p->base,
                   VEC_INTERAL_ERROR
                   "unknown result code when closing out stmtLatestChunk. "
                   "Please file an issue: " REPORT_URL,
                   p->schemaName, p->shadowChunksName);
    goto cleanup;
  }
  rc = SQLITE_OK;

cleanup:
  if (p->stmtLatestChunk) {
    sqlite3_reset(p->stmtLatestChunk);
    sqlite3_clear_bindings(p->stmtLatestChunk);
  }
  return rc;
}

static int vec0_rowids_insert_common(vec0_vtab *p, sqlite3_stmt **ppStmt,
                                     const char *zCol, const char *zInitLabel,
                                     const char *zErrLabel, int constraintCode,
                                     i64 rowidVal, sqlite3_value *idValue,
                                     i64 *outRowid) {
  int rc = SQLITE_OK;
  int entered = 0;
  UNUSED_PARAMETER(entered); // temporary
  if (!*ppStmt) {
    char *zSql = sqlite3_mprintf("INSERT INTO " VEC0_SHADOW_ROWIDS_NAME
                                 "(%s)VALUES (?);",
                                 p->schemaName, p->tableName, zCol);
    if (!zSql) {
      rc = SQLITE_NOMEM;
      goto cleanup;
    }
    rc = sqlite3_prepare_v2(p->db, zSql, -1, ppStmt, 0);
    sqlite3_free(zSql);
    if (rc != SQLITE_OK) {
      vtab_set_error(&p->base,
                     VEC_INTERAL_ERROR "could not initialize '%s' statement",
                     zInitLabel);
      goto cleanup;
    }
  }

#if SQLITE_THREADSAFE
  if (sqlite3_mutex_enter) {
    sqlite3_mutex_enter(sqlite3_db_mutex(p->db));
    entered = 1;
  }
#endif
  if (outRowid) {
    if (idValue) {
      sqlite3_bind_value(*ppStmt, 1, idValue);
    }
  } else {
    sqlite3_bind_int64(*ppStmt, 1, rowidVal);
  }
  rc = sqlite3_step(*ppStmt);

  if (rc != SQLITE_DONE) {
    if (sqlite3_extended_errcode(p->db) == constraintCode) {
      vtab_set_error(&p->base, "UNIQUE constraint failed on %s primary key",
                     p->tableName);
    } else {
      vtab_set_error(&p->base,
                     "Error inserting %s into rowids shadow table: %s",
                     zErrLabel, sqlite3_errmsg(p->db));
    }
    rc = SQLITE_ERROR;
    goto cleanup;
  }

  if (outRowid) {
    *outRowid = sqlite3_last_insert_rowid(p->db);
  }
  rc = SQLITE_OK;

cleanup:
  if (*ppStmt) {
    sqlite3_reset(*ppStmt);
    sqlite3_clear_bindings(*ppStmt);
  }

#if SQLITE_THREADSAFE
  if (sqlite3_mutex_leave && entered) {
    sqlite3_mutex_leave(sqlite3_db_mutex(p->db));
  }
#endif
  return rc;
}

int vec0_rowids_insert_rowid(vec0_vtab *p, i64 rowid) {
  return vec0_rowids_insert_common(p, &p->stmtRowidsInsertRowid, "rowid",
                                   "insert rowids", "rowid",
                                   SQLITE_CONSTRAINT_PRIMARYKEY, rowid, NULL,
                                   NULL);
}

int vec0_rowids_insert_id(vec0_vtab *p, sqlite3_value *idValue, i64 *rowid) {
  return vec0_rowids_insert_common(p, &p->stmtRowidsInsertId, "id",
                                   "insert rowids id", "id",
                                   SQLITE_CONSTRAINT_UNIQUE, 0, idValue, rowid);
}

int vec0_metadata_chunk_size(vec0_metadata_column_kind kind, int chunk_size) {
  switch(kind) {
    case VEC0_METADATA_COLUMN_KIND_BOOLEAN:
      return chunk_size / 8;
    case VEC0_METADATA_COLUMN_KIND_INTEGER:
      return chunk_size * sizeof(i64);
    case VEC0_METADATA_COLUMN_KIND_FLOAT:
      return chunk_size * sizeof(double);
    case VEC0_METADATA_COLUMN_KIND_TEXT:
      return chunk_size * VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH;
  }
  return 0;
}

typedef union {
  i64 i[2];
  double f[2];
} Vec0ZoneMap;

static int vec0_ensure_stmt(vec0_vtab *p, sqlite3_stmt **pStmt, const char *fmt, int col_idx);

// State: 0 = missing/malformed, 1 = new empty chunk, 2 = populated bounds.
static int vec0_zonemap_read(vec0_vtab *p, int column, i64 chunk,
                            Vec0ZoneMap *bounds, int *state) {
  *state = 0;
  int rc = vec0_ensure_stmt(p, &p->stmtZoneMapRead,
                           "SELECT value FROM " VEC0_SHADOW_INFO_NAME " WHERE key=?1", 0);
  if (rc != SQLITE_OK) return rc;
  char key[64];
  sqlite3_snprintf(sizeof(key), key, "zonemap_%02d_%lld", column, chunk);
  sqlite3_stmt *stmt = p->stmtZoneMapRead;
  rc = sqlite3_bind_text(stmt, 1, key, -1, SQLITE_STATIC);
  if (rc == SQLITE_OK) {
    rc = sqlite3_step(stmt);
    if (rc == SQLITE_ROW) {
      if (sqlite3_column_type(stmt, 0) == SQLITE_NULL) {
        *state = 1;
      } else if (sqlite3_column_type(stmt, 0) == SQLITE_BLOB &&
                 sqlite3_column_bytes(stmt, 0) == sizeof(*bounds)) {
        const void *data = sqlite3_column_blob(stmt, 0);
        if (!data) { rc = SQLITE_NOMEM; goto done; }
        memcpy(bounds, data, sizeof(*bounds));
        *state = 2;
      }
      rc = SQLITE_OK;
    } else if (rc == SQLITE_DONE) {
      rc = SQLITE_OK;
    }
  }
done:
  sqlite3_reset(stmt);
  sqlite3_clear_bindings(stmt);
  return rc;
}

static int vec0_zonemap_store(vec0_vtab *p, int column, i64 chunk,
                             const Vec0ZoneMap *bounds) {
  int rc = vec0_ensure_stmt(p, &p->stmtZoneMapWrite,
                           "INSERT OR REPLACE INTO " VEC0_SHADOW_INFO_NAME
                           "(key,value) VALUES (?1,?2)", 0);
  if (rc != SQLITE_OK) return rc;
  char key[64];
  sqlite3_snprintf(sizeof(key), key, "zonemap_%02d_%lld", column, chunk);
  sqlite3_stmt *stmt = p->stmtZoneMapWrite;
  rc = sqlite3_bind_text(stmt, 1, key, -1, SQLITE_STATIC);
  if (rc == SQLITE_OK) {
    rc = bounds ? sqlite3_bind_blob(stmt, 2, bounds, sizeof(*bounds), SQLITE_STATIC)
                : sqlite3_bind_null(stmt, 2);
  }
  if (rc == SQLITE_OK) {
    rc = sqlite3_step(stmt);
    if (rc == SQLITE_DONE) rc = SQLITE_OK;
  }
  sqlite3_reset(stmt);
  sqlite3_clear_bindings(stmt);
  return rc;
}

static int vec0_zonemap_widen(vec0_vtab *p, int column, i64 chunk, sqlite3_value *value) {
  // shortcut: deletions leave wide bounds; rebuild only if pruning loss warrants the write cost.
  vec0_metadata_column_kind kind = p->metadata_columns[column].kind;
  if (kind == VEC0_METADATA_COLUMN_KIND_TEXT) return SQLITE_OK;
  Vec0ZoneMap bounds;
  int state;
  int rc = vec0_zonemap_read(p, column, chunk, &bounds, &state);
  // A missing entry may describe an old, populated chunk: never seed it from one row.
  if (rc != SQLITE_OK || !state) return rc;
  if (kind == VEC0_METADATA_COLUMN_KIND_FLOAT) {
    double v = sqlite3_value_double(value);
    if (state == 1) bounds.f[0] = bounds.f[1] = v;
    else if (!(bounds.f[0] <= bounds.f[1])) return SQLITE_OK;
    else if (v < bounds.f[0]) bounds.f[0] = v;
    else if (v > bounds.f[1]) bounds.f[1] = v;
    else return SQLITE_OK;
  } else {
    i64 v = sqlite3_value_int64(value);
    if (state == 1) bounds.i[0] = bounds.i[1] = v;
    else if (bounds.i[0] > bounds.i[1]) return SQLITE_OK;
    else if (v < bounds.i[0]) bounds.i[0] = v;
    else if (v > bounds.i[1]) bounds.i[1] = v;
    else return SQLITE_OK;
  }
  return vec0_zonemap_store(p, column, chunk, &bounds);
}

int vec0_rowids_update_position(vec0_vtab *p, i64 rowid, i64 chunk_rowid,
                                i64 chunk_offset) {
  int rc = SQLITE_OK;

  if (!p->stmtRowidsUpdatePosition) {
    const char *zSql = sqlite3_mprintf(" UPDATE " VEC0_SHADOW_ROWIDS_NAME
                                       " SET chunk_id = ?, chunk_offset = ?"
                                       " WHERE rowid = ?",
                                       p->schemaName, p->tableName);
    if (!zSql) {
      rc = SQLITE_NOMEM;
      goto cleanup;
    }
    rc = sqlite3_prepare_v2(p->db, zSql, -1, &p->stmtRowidsUpdatePosition, 0);
    sqlite3_free((void *)zSql);
    if (rc != SQLITE_OK) {
      vtab_set_error(&p->base, VEC_INTERAL_ERROR
                     "could not initialize 'update rowids position' statement");
      goto cleanup;
    }
  }

  sqlite3_bind_int64(p->stmtRowidsUpdatePosition, 1, chunk_rowid);
  sqlite3_bind_int64(p->stmtRowidsUpdatePosition, 2, chunk_offset);
  sqlite3_bind_int64(p->stmtRowidsUpdatePosition, 3, rowid);

  rc = sqlite3_step(p->stmtRowidsUpdatePosition);
  if (rc != SQLITE_DONE) {
    // IMP: V21925_05995
    vtab_set_error(&p->base,
                   VEC_INTERAL_ERROR
                   "could not update rowids position for rowid=%lld, "
                   "chunk_rowid=%lld, chunk_offset=%lld",
                   rowid, chunk_rowid, chunk_offset);
    rc = SQLITE_ERROR;
    goto cleanup;
  }
  rc = SQLITE_OK;

cleanup:
  if (p->stmtRowidsUpdatePosition) {
    sqlite3_reset(p->stmtRowidsUpdatePosition);
    sqlite3_clear_bindings(p->stmtRowidsUpdatePosition);
  }

  return rc;
}

/**
 * @brief Adds a new chunk for the vec0 table, and the corresponding vector
 * chunks.
 *
 * Inserts a new row into the _chunks table, with blank data, and uses that new
 * rowid to insert new blank rows into _vector_chunksXX tables.
 *
 * @param p: vec0 table to add new chunk
 * @param paritionKeyValues: Array of partition key valeus for the new chunk, if available
 * @param chunk_rowid: Output pointer, if not NULL, then will be filled with the
 * new chunk rowid.
 * @return int SQLITE_OK on success, error code otherwise.
 */
int vec0_new_chunk(vec0_vtab *p, sqlite3_value ** partitionKeyValues, i64 *chunk_rowid) {
  int rc;
  char *zSql;
  sqlite3_stmt *stmt;
  i64 rowid;

  // Step 1: Insert a new row in _chunks, capture that new rowid
  if(p->numPartitionColumns > 0) {
    sqlite3_str * s = sqlite3_str_new(NULL);
    sqlite3_str_appendf(s, "INSERT INTO " VEC0_SHADOW_CHUNKS_NAME, p->schemaName, p->tableName);
    sqlite3_str_appendall(s, "(size, validity, rowids");
    for(int i = 0; i < p->numPartitionColumns; i++) {
      sqlite3_str_appendf(s, ", partition%02d", i);
    }
    sqlite3_str_appendall(s, ") VALUES (?, ?, ?");
    for(int i = 0; i < p->numPartitionColumns; i++) {
      sqlite3_str_appendall(s, ", ?");
    }
    sqlite3_str_appendall(s, ")");

    zSql = sqlite3_str_finish(s);
  }else {
    zSql = sqlite3_mprintf("INSERT INTO " VEC0_SHADOW_CHUNKS_NAME
                         "(size, validity, rowids) "
                         "VALUES (?, ?, ?);",
                         p->schemaName, p->tableName);
  }

  if (!zSql) {
    return SQLITE_NOMEM;
  }
  rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, NULL);
  sqlite3_free(zSql);
  if (rc != SQLITE_OK) {
    sqlite3_finalize(stmt);
    return rc;
  }

#if SQLITE_THREADSAFE
  if (sqlite3_mutex_enter) {
    sqlite3_mutex_enter(sqlite3_db_mutex(p->db));
  }
#endif

  sqlite3_bind_int64(stmt, 1, p->chunk_size);               // size
  sqlite3_bind_zeroblob(stmt, 2, p->chunk_size / CHAR_BIT); // validity bitmap
  sqlite3_bind_zeroblob(stmt, 3, p->chunk_size * sizeof(i64)); // rowids

  for(int i = 0; i < p->numPartitionColumns; i++) {
    sqlite3_bind_value(stmt, 4 + i, partitionKeyValues[i]);
  }

  rc = sqlite3_step(stmt);
  int failed = rc != SQLITE_DONE;
  rowid = sqlite3_last_insert_rowid(p->db);
#if SQLITE_THREADSAFE
  if (sqlite3_mutex_leave) {
    sqlite3_mutex_leave(sqlite3_db_mutex(p->db));
  }
#endif
  sqlite3_finalize(stmt);
  if (failed) {
    return SQLITE_ERROR;
  }

  // Step 2: Create new vector chunks for each vector column, with
  //          that new chunk_rowid.
  //
  // SHADOW_TABLE_ROWID_QUIRK: The _vector_chunksNN and _metadatachunksNN
  // shadow tables declare "rowid PRIMARY KEY" without the INTEGER type, so
  // the user-defined "rowid" column is NOT an alias for the internal SQLite
  // rowid (_rowid_). When only appending rows these two happen to stay in
  // sync, but after a chunk is deleted (vec0Update_Delete_DeleteChunk)
  // and a new one is created, the auto-assigned _rowid_ can diverge from the
  // user "rowid" value. Since sqlite3_blob_open() addresses rows by internal
  // _rowid_, we must explicitly set BOTH _rowid_ and "rowid" to the same
  // value so that later blob operations can find the row.
  //
  // The correct long-term fix is changing the schema to
  //   "rowid INTEGER PRIMARY KEY"
  // which makes it a true alias, but that would break existing databases.

  for (int i = 0; i < vec0_num_defined_user_columns(p); i++) {
    if(p->user_column_kinds[i] != SQLITE_VEC0_USER_COLUMN_KIND_VECTOR) {
      continue;
    }
    int vector_column_idx = p->user_column_idxs[i];

    // Non-FLAT columns (rescore, IVF, DiskANN) don't use _vector_chunks
    if (!vec0_column_in_chunks(p, vector_column_idx)) {
      continue;
    }

    i64 vectorsSize =
        p->chunk_size * vector_column_byte_size(p->vector_columns[vector_column_idx]);

    // See SHADOW_TABLE_ROWID_QUIRK above for why _rowid_ and rowid are both set.
    zSql = sqlite3_mprintf("INSERT INTO " VEC0_SHADOW_VECTOR_N_NAME
                           "(_rowid_, rowid, vectors)"
                           "VALUES (?, ?, ?)",
                           p->schemaName, p->tableName, vector_column_idx);
    if (!zSql) {
      return SQLITE_NOMEM;
    }
    rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, NULL);
    sqlite3_free(zSql);

    if (rc != SQLITE_OK) {
      sqlite3_finalize(stmt);
      return rc;
    }

    sqlite3_bind_int64(stmt, 1, rowid);  // _rowid_ (internal SQLite rowid)
    sqlite3_bind_int64(stmt, 2, rowid);  // rowid   (user-defined column)
    sqlite3_bind_zeroblob64(stmt, 3, vectorsSize);

    rc = sqlite3_step(stmt);
    sqlite3_finalize(stmt);
    if (rc != SQLITE_DONE) {
      return rc;
    }
  }

#if SQLITE_VEC_ENABLE_RESCORE
  // Create new rescore chunks for each rescore-enabled vector column
  rc = rescore_new_chunk(p, rowid);
  if (rc != SQLITE_OK) {
    return rc;
  }
#endif

  // Step 3: Create new metadata chunks for each metadata column
  for (int i = 0; i < vec0_num_defined_user_columns(p); i++) {
    if(p->user_column_kinds[i] != SQLITE_VEC0_USER_COLUMN_KIND_METADATA) {
      continue;
    }
    int metadata_column_idx = p->user_column_idxs[i];
    // See SHADOW_TABLE_ROWID_QUIRK above for why _rowid_ and rowid are both set.
    zSql = sqlite3_mprintf("INSERT INTO " VEC0_SHADOW_METADATA_N_NAME
                           "(_rowid_, rowid, data)"
                           "VALUES (?, ?, ?)",
                           p->schemaName, p->tableName, metadata_column_idx);
    if (!zSql) {
      return SQLITE_NOMEM;
    }
    rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, NULL);
    sqlite3_free(zSql);

    if (rc != SQLITE_OK) {
      sqlite3_finalize(stmt);
      return rc;
    }

    sqlite3_bind_int64(stmt, 1, rowid);  // _rowid_ (internal SQLite rowid)
    sqlite3_bind_int64(stmt, 2, rowid);  // rowid   (user-defined column)
    sqlite3_bind_zeroblob64(stmt, 3, vec0_metadata_chunk_size(p->metadata_columns[metadata_column_idx].kind, p->chunk_size));

    rc = sqlite3_step(stmt);
    sqlite3_finalize(stmt);
    if (rc != SQLITE_DONE) {
      return rc;
    }
    if (p->zoneMaps &&
        p->metadata_columns[metadata_column_idx].kind != VEC0_METADATA_COLUMN_KIND_TEXT) {
      rc = vec0_zonemap_store(p, metadata_column_idx, rowid, NULL);
      if (rc != SQLITE_OK) return rc;
    }
  }


  if (chunk_rowid) {
    *chunk_rowid = rowid;
  }

  return SQLITE_OK;
}

struct vec0_query_fullscan_data {
  // Every rowid, in storage order as of the scan's start.
  sqlite3_stmt *rowids_stmt;
  i8 done;
  // Per flat vector column, a handle on the vectors blob of the chunk the scan
  // last read from. A chunk's blob holds chunk_size vectors, and the first read
  // through a newly opened handle walks the blob's overflow pages up to the
  // row's offset, so a scan keeps it open across the chunk's rows instead of
  // opening it once per row.
  sqlite3_blob *vectorBlobs[VEC0_MAX_VECTOR_COLUMNS];
  i64 vectorBlobChunkIds[VEC0_MAX_VECTOR_COLUMNS];
};
void vec0_query_fullscan_data_clear(
    struct vec0_query_fullscan_data *fullscan_data) {
  if (!fullscan_data)
    return;

  if (fullscan_data->rowids_stmt) {
    sqlite3_finalize(fullscan_data->rowids_stmt);
    fullscan_data->rowids_stmt = NULL;
  }
  for (int i = 0; i < VEC0_MAX_VECTOR_COLUMNS; i++) {
    sqlite3_blob_close(fullscan_data->vectorBlobs[i]);
    fullscan_data->vectorBlobs[i] = NULL;
  }
}

struct vec0_query_knn_data {
  i64 k;
  i64 k_used;
  // Array of rowids of size k. Must be freed with sqlite3_free().
  i64 *rowids;
  // Array of distances of size k. Must be freed with sqlite3_free().
  f32 *distances;
  int exact_order;
  i64 current_idx;
  int prefetched;
};
void vec0_query_knn_data_clear(struct vec0_query_knn_data *knn_data) {
  if (!knn_data)
    return;

  if (knn_data->rowids) {
    sqlite3_free(knn_data->rowids);
    knn_data->rowids = NULL;
  }
  if (knn_data->distances) {
    sqlite3_free(knn_data->distances);
    knn_data->distances = NULL;
  }
}

struct vec0_query_point_data {
  i64 rowid;
  void *vectors[VEC0_MAX_VECTOR_COLUMNS];
  int done;
};
void vec0_query_point_data_clear(struct vec0_query_point_data *point_data) {
  if (!point_data)
    return;
  for (int i = 0; i < VEC0_MAX_VECTOR_COLUMNS; i++) {
    sqlite3_free(point_data->vectors[i]);
    point_data->vectors[i] = NULL;
  }
}

typedef enum {
  // If any values are updated, please update the ARCHITECTURE.md docs accordingly!

 VEC0_QUERY_PLAN_FULLSCAN = '1',
 VEC0_QUERY_PLAN_POINT = '2',
 VEC0_QUERY_PLAN_KNN = '3',
} vec0_query_plan;

typedef struct vec0_cursor vec0_cursor;
struct vec0_cursor {
  sqlite3_vtab_cursor base;

  vec0_query_plan query_plan;
  struct vec0_query_fullscan_data *fullscan_data;
  struct vec0_query_knn_data *knn_data;
  struct vec0_query_point_data *point_data;
};

void vec0_cursor_clear(vec0_cursor *pCur) {
  if (pCur->fullscan_data) {
    vec0_query_fullscan_data_clear(pCur->fullscan_data);
    sqlite3_free(pCur->fullscan_data);
    pCur->fullscan_data = NULL;
  }
  if (pCur->knn_data) {
    vec0_query_knn_data_clear(pCur->knn_data);
    sqlite3_free(pCur->knn_data);
    pCur->knn_data = NULL;
  }
  if (pCur->point_data) {
    vec0_query_point_data_clear(pCur->point_data);
    sqlite3_free(pCur->point_data);
    pCur->point_data = NULL;
  }
}

/**
 * Prepare a statement once and cache it in *pStmt. `fmt` is formatted with
 * the schema name, table name and vector column index, in that order.
 */
static int vec0_ensure_stmt(vec0_vtab *p, sqlite3_stmt **pStmt, const char *fmt,
                            int col_idx) {
  if (*pStmt) return SQLITE_OK;
  char *zSql = sqlite3_mprintf(fmt, p->schemaName, p->tableName, col_idx);
  if (!zSql) return SQLITE_NOMEM;
  int rc = sqlite3_prepare_v2(p->db, zSql, -1, pStmt, NULL);
  sqlite3_free(zSql);
  return rc;
}

/** Run a one-off statement whose only parameter is a rowid. */
static int vec0_exec_rowid(vec0_vtab *p, const char *fmt, int col_idx, i64 rowid) {
  sqlite3_stmt *s = NULL;
  char *zSql = sqlite3_mprintf(fmt, p->schemaName, p->tableName, col_idx);
  if (!zSql) return SQLITE_NOMEM;
  int rc = sqlite3_prepare_v2(p->db, zSql, -1, &s, NULL);
  sqlite3_free(zSql);
  if (rc != SQLITE_OK) return rc;
  sqlite3_bind_int64(s, 1, rowid);
  rc = sqlite3_step(s);
  sqlite3_finalize(s);
  return rc == SQLITE_DONE ? SQLITE_OK : rc;
}

// IVF index implementation — #include'd here after all struct/helper definitions
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
#include "sqlite-vec-ivf-kmeans.c"
#include "sqlite-vec-ivf.c"
#endif
#if SQLITE_VEC_ENABLE_HNSW
#include "sqlite-vec-hnsw.c"
#endif
#include "sqlite-vec-graph.c"

#define VEC_CONSTRUCTOR_ERROR "vec0 constructor error: "
#define SQLITE_VEC_CHUNK_SIZE_MAX 4096

struct Vec0InitOptions {
  int chunk_size;
  bool zoneMaps;
  int user_column_idx;
  char *storageName;
  char *storageUri;
  char *pkColumnName;
  int pkColumnNameLength;
  int pkColumnType;
};

static int vec0_exec_ddl(sqlite3 *db, char *zSql, char **pzErr,
                         const char *tableDesc) {
  sqlite3_stmt *stmt = NULL;
  if (!zSql) {
    return SQLITE_NOMEM;
  }
  int rc = sqlite3_prepare_v2(db, zSql, -1, &stmt, NULL);
  sqlite3_free(zSql);
  if (rc != SQLITE_OK || sqlite3_step(stmt) != SQLITE_DONE) {
    sqlite3_finalize(stmt);
    *pzErr = sqlite3_mprintf("Could not create %s: %s", tableDesc,
                             sqlite3_errmsg(db));
    return SQLITE_ERROR;
  }
  sqlite3_finalize(stmt);
  return SQLITE_OK;
}

static int vec0_init_add_vector_column(vec0_vtab *pNew,
                                       struct Vec0InitOptions *opt,
                                       struct VectorColumnDefinition *vecColumn,
                                       char **pzErr) {
  if (pNew->numVectorColumns >= VEC0_MAX_VECTOR_COLUMNS) {
    sqlite3_free(vecColumn->name);
    *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR
                             "Too many provided vector columns, maximum %d",
                             VEC0_MAX_VECTOR_COLUMNS);
    return SQLITE_ERROR;
  }
  if (vecColumn->dimensions > SQLITE_VEC_VEC0_MAX_DIMENSIONS) {
    sqlite3_free(vecColumn->name);
    *pzErr = sqlite3_mprintf(
        VEC_CONSTRUCTOR_ERROR
        "Dimension on vector column too large, provided %lld, maximum %lld",
        (i64)vecColumn->dimensions, SQLITE_VEC_VEC0_MAX_DIMENSIONS);
    return SQLITE_ERROR;
  }
  if (vecColumn->index_type == VEC0_INDEX_TYPE_DISKANN) {
    if (vecColumn->element_type == SQLITE_VEC_ELEMENT_TYPE_BIT) {
      sqlite3_free(vecColumn->name);
      *pzErr = sqlite3_mprintf(
          VEC_CONSTRUCTOR_ERROR
          "DiskANN index is not supported on bit vector columns");
      return SQLITE_ERROR;
    }
    if (vecColumn->diskann.quantizer_type == VEC0_DISKANN_QUANTIZER_BINARY &&
        (vecColumn->dimensions % CHAR_BIT) != 0) {
      sqlite3_free(vecColumn->name);
      *pzErr = sqlite3_mprintf(
          VEC_CONSTRUCTOR_ERROR
          "DiskANN with binary quantizer requires dimensions divisible by 8");
      return SQLITE_ERROR;
    }
  }
  int idx = pNew->numVectorColumns;
  pNew->user_column_kinds[opt->user_column_idx] =
      SQLITE_VEC0_USER_COLUMN_KIND_VECTOR;
  pNew->user_column_idxs[opt->user_column_idx] = idx;
  memcpy(&pNew->vector_columns[idx], vecColumn, sizeof(*vecColumn));
  pNew->numVectorColumns++;
  opt->user_column_idx++;
  return SQLITE_OK;
}

static int vec0_init_apply_table_option(struct Vec0InitOptions *opt,
                                        const char *key, int keyLength,
                                        const char *value, int valueLength,
                                        char **pzErr) {
  if (keyLength == 7 && sqlite3_strnicmp(key, "storage", 7) == 0) {
    sqlite3_free(opt->storageName);
    opt->storageName = sqlite3_mprintf("%.*s", valueLength, value);
    return opt->storageName ? SQLITE_OK : SQLITE_NOMEM;
  }
  if (keyLength == 9 && sqlite3_strnicmp(key, "zone_maps", 9) == 0) {
    if (valueLength != 1 || *value != '1' || opt->zoneMaps) {
      *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR
                               "specify zone_maps=1 only once");
      return SQLITE_ERROR;
    }
    opt->zoneMaps = true;
    return SQLITE_OK;
  }
  if (sqlite3_strnicmp(key, "chunk_size", keyLength) == 0) {
    int chunk_size = atoi(value);
    if (chunk_size <= 0) {
      *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR
                               "chunk_size must be a non-zero positive integer");
      return SQLITE_ERROR;
    }
    if ((chunk_size % 8) != 0) {
      *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR
                               "chunk_size must be divisible by 8");
      return SQLITE_ERROR;
    }
    if (chunk_size > SQLITE_VEC_CHUNK_SIZE_MAX) {
      *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR "chunk_size too large");
      return SQLITE_ERROR;
    }
    opt->chunk_size = chunk_size;
    return SQLITE_OK;
  }
  *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR "Unknown table option: %.*s",
                           keyLength, key);
  return SQLITE_ERROR;
}

static int vec0_init_parse_table_option(struct Vec0InitOptions *opt,
                                        const char *arg, int argLen,
                                        char **pzErr) {
  char *zStr = NULL;
  int src = vec0_parse_string_option(arg, "storage_uri", &zStr);
  if (src == SQLITE_ERROR || src == SQLITE_NOMEM) {
    *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR
                             "storage_uri must be a single-quoted string");
    return SQLITE_ERROR;
  }
  if (src == SQLITE_OK) {
    sqlite3_free(opt->storageUri);
    opt->storageUri = zStr;
    return SQLITE_OK;
  }

  char *key = NULL;
  char *value = NULL;
  int keyLength = 0, valueLength = 0;
  int rc =
      vec0_parse_table_option(arg, argLen, &key, &keyLength, &value, &valueLength);
  if (rc == SQLITE_ERROR) {
    *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR
                             "could not parse table option '%s'",
                             arg);
    return SQLITE_ERROR;
  }
  if (rc != SQLITE_OK) {
    return SQLITE_EMPTY;
  }

  return vec0_init_apply_table_option(opt, key, keyLength, value, valueLength, pzErr);
}

static int vec0_init_try_aux_or_meta_column(vec0_vtab *pNew,
                                            struct Vec0InitOptions *opt,
                                            const char *arg, int argLen,
                                            char **pzErr) {
  char *cName = NULL;
  int cNameLength = 0;
  int cType = 0;
  if (vec0_parse_auxiliary_column_definition(arg, argLen, &cName, &cNameLength,
                                             &cType) == SQLITE_OK) {
    if (pNew->numAuxiliaryColumns >= VEC0_MAX_AUXILIARY_COLUMNS) {
      *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR
                               "More than %d auxiliary columns were provided",
                               VEC0_MAX_AUXILIARY_COLUMNS);
      return SQLITE_ERROR;
    }
    int idx = pNew->numAuxiliaryColumns;
    struct Vec0AuxiliaryColumnDefinition *col = &pNew->auxiliary_columns[idx];
    col->type = cType;
    col->name_length = cNameLength;
    col->name = sqlite3_mprintf("%.*s", cNameLength, cName);
    if (!col->name) return SQLITE_NOMEM;
    pNew->user_column_kinds[opt->user_column_idx] =
        SQLITE_VEC0_USER_COLUMN_KIND_AUXILIARY;
    pNew->user_column_idxs[opt->user_column_idx] = idx;
    pNew->numAuxiliaryColumns++;
    opt->user_column_idx++;
    return SQLITE_OK;
  }

  vec0_metadata_column_kind kind;
  if (vec0_parse_metadata_column_definition(arg, argLen, &cName, &cNameLength,
                                            &kind) == SQLITE_OK) {
    if (pNew->numMetadataColumns >= VEC0_MAX_METADATA_COLUMNS) {
      *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR
                               "More than %d metadata columns were provided",
                               VEC0_MAX_METADATA_COLUMNS);
      return SQLITE_ERROR;
    }
    int idx = pNew->numMetadataColumns;
    struct Vec0MetadataColumnDefinition *col = &pNew->metadata_columns[idx];
    col->kind = kind;
    col->name_length = cNameLength;
    col->name = sqlite3_mprintf("%.*s", cNameLength, cName);
    if (!col->name) return SQLITE_NOMEM;
    pNew->user_column_kinds[opt->user_column_idx] =
        SQLITE_VEC0_USER_COLUMN_KIND_METADATA;
    pNew->user_column_idxs[opt->user_column_idx] = idx;
    pNew->numMetadataColumns++;
    opt->user_column_idx++;
    return SQLITE_OK;
  }
  return SQLITE_EMPTY;
}

static int vec0_init_parse_arg(vec0_vtab *pNew, struct Vec0InitOptions *opt,
                               const char *arg, char **pzErr) {
  int argLen = (int)strlen(arg);
  struct VectorColumnDefinition vecColumn;
  int rc = vec0_parse_vector_column(arg, argLen, &vecColumn);
  if (rc == SQLITE_ERROR) {
    *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR
                             "could not parse vector column '%s'",
                             arg);
    return SQLITE_ERROR;
  }
  if (rc == SQLITE_OK) {
    return vec0_init_add_vector_column(pNew, opt, &vecColumn, pzErr);
  }

  char *cName = NULL;
  int cNameLength = 0;
  int cType = 0;
  if (vec0_parse_partition_key_definition(arg, argLen, &cName, &cNameLength,
                                          &cType) == SQLITE_OK) {
    if (pNew->numPartitionColumns >= VEC0_MAX_PARTITION_COLUMNS) {
      *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR
                               "More than %d partition key columns were provided",
                               VEC0_MAX_PARTITION_COLUMNS);
      return SQLITE_ERROR;
    }
    int idx = pNew->numPartitionColumns;
    struct Vec0PartitionColumnDefinition *col = &pNew->paritition_columns[idx];
    col->type = cType;
    col->name_length = cNameLength;
    col->name = sqlite3_mprintf("%.*s", cNameLength, cName);
    if (!col->name) return SQLITE_NOMEM;
    pNew->user_column_kinds[opt->user_column_idx] =
        SQLITE_VEC0_USER_COLUMN_KIND_PARTITION;
    pNew->user_column_idxs[opt->user_column_idx] = idx;
    pNew->numPartitionColumns++;
    opt->user_column_idx++;
    return SQLITE_OK;
  }

  if (vec0_parse_primary_key_definition(arg, argLen, &cName, &cNameLength,
                                        &cType) == SQLITE_OK) {
    if (opt->pkColumnName) {
      *pzErr = sqlite3_mprintf(
          VEC_CONSTRUCTOR_ERROR
          "More than one primary key definition was provided, vec0 only "
          "suports a single primary key column");
      return SQLITE_ERROR;
    }
    opt->pkColumnName = cName;
    opt->pkColumnNameLength = cNameLength;
    opt->pkColumnType = cType;
    return SQLITE_OK;
  }

  rc = vec0_init_try_aux_or_meta_column(pNew, opt, arg, argLen, pzErr);
  if (rc != SQLITE_EMPTY) return rc;

  rc = vec0_init_parse_table_option(opt, arg, argLen, pzErr);
  if (rc != SQLITE_EMPTY) return rc;

  *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR "Could not parse '%s'", arg);
  return SQLITE_ERROR;
}

static int vec0_forbid_meta_or_partition(vec0_vtab *pNew, const char *metaMsg,
                                         const char *partMsg, char **pzErr) {
  if (pNew->numMetadataColumns > 0) {
    *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR "%s", metaMsg);
    return SQLITE_ERROR;
  }
  if (pNew->numPartitionColumns > 0) {
    *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR "%s", partMsg);
    return SQLITE_ERROR;
  }
  return SQLITE_OK;
}

static int vec0_init_validate_index_compat(vec0_vtab *pNew, char **pzErr) {
  if (pNew->numVectorColumns <= 0) {
    *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR
                             "At least one vector column is required");
    return SQLITE_ERROR;
  }
  for (int i = 0; i < pNew->numVectorColumns; i++) {
    enum Vec0IndexType t = pNew->vector_columns[i].index_type;
#if SQLITE_VEC_ENABLE_RESCORE
    if (t == VEC0_INDEX_TYPE_RESCORE) {
      return vec0_forbid_meta_or_partition(
          pNew, "Metadata columns are not supported with rescore indexes",
          "Partition key columns are not supported with rescore indexes",
          pzErr);
    }
#endif
    if (t == VEC0_INDEX_TYPE_IVF) {
      if (pNew->numPartitionColumns > 0) {
        *pzErr = sqlite3_mprintf(
            VEC_CONSTRUCTOR_ERROR
            "partition key columns are not supported with IVF indexes");
        return SQLITE_ERROR;
      }
      if (pNew->numMetadataColumns > 0) {
        *pzErr = sqlite3_mprintf(
            VEC_CONSTRUCTOR_ERROR
            "metadata columns are not supported with IVF indexes");
        return SQLITE_ERROR;
      }
    }
    if (t == VEC0_INDEX_TYPE_DISKANN || t == VEC0_INDEX_TYPE_HNSW) {
      const char *name = t == VEC0_INDEX_TYPE_DISKANN ? "DiskANN" : "HNSW";
      if (pNew->numMetadataColumns > 0) {
        *pzErr = sqlite3_mprintf(
            VEC_CONSTRUCTOR_ERROR
            "Metadata columns are not supported with %s-indexed vector columns",
            name);
        return SQLITE_ERROR;
      }
      if (pNew->numPartitionColumns > 0) {
        *pzErr = sqlite3_mprintf(
            VEC_CONSTRUCTOR_ERROR
            "Partition key columns are not supported with %s-indexed vector columns",
            name);
        return SQLITE_ERROR;
      }
    }
  }
  return SQLITE_OK;
}

static int vec0_check_col_name_conflict(const char *colName, int colNameLen,
                                        const char *tblName, int tblNameLen,
                                        char **pzErr) {
  if (colNameLen == tblNameLen &&
      sqlite3_strnicmp(colName, tblName, tblNameLen) == 0) {
    *pzErr = sqlite3_mprintf(
        VEC_CONSTRUCTOR_ERROR
        "column name '%s' conflicts with table name (reserved for command column)",
        tblName);
    return SQLITE_ERROR;
  }
  return SQLITE_OK;
}

static int vec0_init_resolve_command_column(sqlite3 *db, vec0_vtab *pNew,
                                            const char *schemaName,
                                            const char *tblName, bool isCreate,
                                            char **pzErr) {
  if (isCreate) {
    int tblNameLen = (int)strlen(tblName);
    for (int i = 0; i < pNew->numVectorColumns; i++) {
      if (vec0_check_col_name_conflict(pNew->vector_columns[i].name,
                                       pNew->vector_columns[i].name_length,
                                       tblName, tblNameLen, pzErr) != SQLITE_OK) {
        return SQLITE_ERROR;
      }
    }
    for (int i = 0; i < pNew->numPartitionColumns; i++) {
      if (vec0_check_col_name_conflict(pNew->paritition_columns[i].name,
                                       pNew->paritition_columns[i].name_length,
                                       tblName, tblNameLen, pzErr) != SQLITE_OK) {
        return SQLITE_ERROR;
      }
    }
    for (int i = 0; i < pNew->numAuxiliaryColumns; i++) {
      if (vec0_check_col_name_conflict(pNew->auxiliary_columns[i].name,
                                       pNew->auxiliary_columns[i].name_length,
                                       tblName, tblNameLen, pzErr) != SQLITE_OK) {
        return SQLITE_ERROR;
      }
    }
    for (int i = 0; i < pNew->numMetadataColumns; i++) {
      if (vec0_check_col_name_conflict(pNew->metadata_columns[i].name,
                                       pNew->metadata_columns[i].name_length,
                                       tblName, tblNameLen, pzErr) != SQLITE_OK) {
        return SQLITE_ERROR;
      }
    }
    pNew->hasCommandColumn = 1;
    return SQLITE_OK;
  }

  int hasCommandColumn = 0;
  sqlite3_stmt *stmtInfo = NULL;
  char *zInfoSql = sqlite3_mprintf(
      "SELECT value FROM " VEC0_SHADOW_INFO_NAME " WHERE key = 'CREATE_VERSION_PATCH'",
      schemaName, tblName);
  if (zInfoSql) {
    int infoRc = sqlite3_prepare_v2(db, zInfoSql, -1, &stmtInfo, NULL);
    sqlite3_free(zInfoSql);
    if (infoRc == SQLITE_OK && sqlite3_step(stmtInfo) == SQLITE_ROW) {
      int patch = sqlite3_column_int(stmtInfo, 0);
      hasCommandColumn = (patch >= 10); // v0.1.10+
    }
    sqlite3_finalize(stmtInfo);
  }
  pNew->hasCommandColumn = hasCommandColumn;
  return SQLITE_OK;
}

static int vec0_init_declare_vtab(sqlite3 *db, vec0_vtab *pNew,
                                  const struct Vec0InitOptions *opt,
                                  const char *tableName, char **pzErr) {
  sqlite3_str *createStr = sqlite3_str_new(NULL);
  sqlite3_str_appendall(createStr, "CREATE TABLE x(");
  if (opt->pkColumnName) {
    sqlite3_str_appendf(createStr, "\"%.*w\" primary key, ",
                        opt->pkColumnNameLength, opt->pkColumnName);
  } else {
    sqlite3_str_appendall(createStr, "rowid, ");
  }
  int totalCols = pNew->numVectorColumns + pNew->numPartitionColumns +
                  pNew->numAuxiliaryColumns + pNew->numMetadataColumns;
  for (int i = 0; i < totalCols; i++) {
    int idx = pNew->user_column_idxs[i];
    switch (pNew->user_column_kinds[i]) {
    case SQLITE_VEC0_USER_COLUMN_KIND_VECTOR:
      sqlite3_str_appendf(createStr, "\"%.*w\", ",
                          pNew->vector_columns[idx].name_length,
                          pNew->vector_columns[idx].name);
      break;
    case SQLITE_VEC0_USER_COLUMN_KIND_PARTITION:
      sqlite3_str_appendf(createStr, "\"%.*w\", ",
                          pNew->paritition_columns[idx].name_length,
                          pNew->paritition_columns[idx].name);
      break;
    case SQLITE_VEC0_USER_COLUMN_KIND_AUXILIARY:
      sqlite3_str_appendf(createStr, "\"%.*w\", ",
                          pNew->auxiliary_columns[idx].name_length,
                          pNew->auxiliary_columns[idx].name);
      break;
    case SQLITE_VEC0_USER_COLUMN_KIND_METADATA:
      sqlite3_str_appendf(createStr, "\"%.*w\", ",
                          pNew->metadata_columns[idx].name_length,
                          pNew->metadata_columns[idx].name);
      break;
    }
  }
  if (pNew->hasCommandColumn) {
    sqlite3_str_appendf(
        createStr,
        " \"%w\" hidden, distance hidden, k hidden, mmr_lambda hidden",
        tableName);
  } else {
    sqlite3_str_appendall(createStr,
                          " distance hidden, k hidden, mmr_lambda hidden");
  }
  // Storage providers are opened after declaration. Check the parsed option
  // here so an external store cannot accidentally advertise the native scan.
  pNew->exact_columns = 0;
#if VEC_EXACT_FLAT
  if (sqlite3_libversion_number() >= 3038000 && totalCols == 1 &&
      pNew->numVectorColumns == 1 && !opt->pkColumnName && !opt->storageName &&
      vec0_column_in_chunks(pNew, 0) &&
      pNew->vector_columns[0].element_type == SQLITE_VEC_ELEMENT_TYPE_FLOAT32 &&
      pNew->vector_columns[0].distance_metric == VEC0_DISTANCE_METRIC_L2 &&
      pNew->vector_columns[0].dimensions <= 4096) {
    const struct VectorColumnDefinition *v = &pNew->vector_columns[0];
    pNew->exact_columns =
        sqlite3_stricmp(tableName, "exact_rank") &&
        sqlite3_stricmp(tableName, "exact_k") &&
        !(v->name_length == 10 &&
          !sqlite3_strnicmp(v->name, "exact_rank", 10)) &&
        !(v->name_length == 7 && !sqlite3_strnicmp(v->name, "exact_k", 7));
  }
#endif
  sqlite3_str_appendall(createStr,
                        pNew->exact_columns
                            ? ", exact_rank integer hidden, exact_k hidden) "
                            : ") ");
  if (opt->pkColumnName) {
    sqlite3_str_appendall(createStr, "without rowid ");
  }
  char *zSql = sqlite3_str_finish(createStr);
  if (!zSql) {
    return SQLITE_NOMEM;
  }
  int rc = sqlite3_declare_vtab(db, zSql);
  sqlite3_free(zSql);
  if (rc != SQLITE_OK) {
    *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR
                             "could not declare virtual table, '%s'",
                             sqlite3_errmsg(db));
    return SQLITE_ERROR;
  }
  return SQLITE_OK;
}

static const sqlite3_vec_storage_methods *
vec0_storage_lookup(sqlite3 *db, const char *storageName, char **pzErr) {
  const sqlite3_vec_storage_methods *m = NULL;
#if SQLITE_VERSION_NUMBER >= 3044000
  if (sqlite3_libversion_number() >= 3044000) {
    char *zKey =
        sqlite3_mprintf(SQLITE_VEC_STORAGE_KEY_PREFIX "%s", storageName);
    if (!zKey) return NULL;
    m = sqlite3_get_clientdata(db, zKey);
    sqlite3_free(zKey);
  }
#endif
  if (!m || m->iVersion < 1) {
    *pzErr = sqlite3_mprintf(
        VEC_CONSTRUCTOR_ERROR
        "storage provider '%s' is not available on this connection "
        "(the hybrid build, dist/vec0_lance, provides 'lance')",
        storageName);
    return NULL;
  }
  return m;
}

static int vec0_storage_open_handle(sqlite3 *db, vec0_vtab *pNew,
                                    const sqlite3_vec_storage_methods *m,
                                    const char *storageName,
                                    const char *storageUri, bool isCreate,
                                    char **pzErr) {
  const char *azCol[VEC0_MAX_AUXILIARY_COLUMNS];
  int aType[VEC0_MAX_AUXILIARY_COLUMNS];
  const char *azVec[VEC0_MAX_VECTOR_COLUMNS];
  int aVecBytes[VEC0_MAX_VECTOR_COLUMNS], aVecDims[VEC0_MAX_VECTOR_COLUMNS];
  int nNames = 0, nVecNames = 0;
  for (; nNames < pNew->numAuxiliaryColumns; nNames++) {
    struct Vec0AuxiliaryColumnDefinition *c = &pNew->auxiliary_columns[nNames];
    azCol[nNames] = sqlite3_mprintf("%.*s", c->name_length, c->name);
    aType[nNames] = c->type;
    if (!azCol[nNames]) break;
  }
  for (; nVecNames < pNew->numVectorColumns; nVecNames++) {
    struct VectorColumnDefinition *c = &pNew->vector_columns[nVecNames];
    azVec[nVecNames] = sqlite3_mprintf("%.*s", c->name_length, c->name);
    aVecBytes[nVecNames] = (int)vector_column_byte_size(*c);
    aVecDims[nVecNames] = c->element_type == SQLITE_VEC_ELEMENT_TYPE_FLOAT32
                              ? (int)c->dimensions
                              : 0;
    if (!azVec[nVecNames]) break;
  }
  int orc = (nNames < pNew->numAuxiliaryColumns ||
             nVecNames < pNew->numVectorColumns)
                ? SQLITE_NOMEM
                : m->xOpen(db, pNew->schemaName, pNew->tableName, storageUri,
                           isCreate, pNew->numAuxiliaryColumns, azCol, aType,
                           pNew->numVectorColumns, azVec, aVecBytes, aVecDims,
                           &pNew->storageHandle, pzErr);
  for (int i = 0; i < nNames; i++) sqlite3_free((char *)azCol[i]);
  for (int i = 0; i < nVecNames; i++) sqlite3_free((char *)azVec[i]);
  if (orc != SQLITE_OK) {
    if (!*pzErr) {
      *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR
                               "could not open storage '%s': %s",
                               storageName, sqlite3_errstr(orc));
    }
    return SQLITE_ERROR;
  }
  pNew->storage = m;
  return SQLITE_OK;
}

static int vec0_init_open_storage(sqlite3 *db, vec0_vtab *pNew,
                                  const char *storageName,
                                  const char *storageUri, bool isCreate,
                                  char **pzErr) {
  if (storageUri && !storageName) {
    *pzErr = sqlite3_mprintf(VEC_CONSTRUCTOR_ERROR
                             "storage_uri needs storage=<provider>");
    return SQLITE_ERROR;
  }
  if (!storageName) return SQLITE_OK;
  for (int i = 0; i < pNew->numVectorColumns; i++) {
    enum Vec0IndexType t = pNew->vector_columns[i].index_type;
    if (t != VEC0_INDEX_TYPE_FLAT && t != VEC0_INDEX_TYPE_HNSW) {
      *pzErr = sqlite3_mprintf(
          VEC_CONSTRUCTOR_ERROR
          "storage=%s supports flat and hnsw vector columns",
          storageName);
      return SQLITE_ERROR;
    }
  }
  if (pNew->numMetadataColumns > 0 || pNew->numPartitionColumns > 0) {
    *pzErr = sqlite3_mprintf(
        VEC_CONSTRUCTOR_ERROR
        "storage=%s does not support metadata or partition key columns",
        storageName);
    return SQLITE_ERROR;
  }
  const sqlite3_vec_storage_methods *m =
      vec0_storage_lookup(db, storageName, pzErr);
  if (!m) return SQLITE_ERROR;
  return vec0_storage_open_handle(db, pNew, m, storageName, storageUri,
                                  isCreate, pzErr);
}

static int vec0_init_shadow_names(vec0_vtab *pNew, const char *tableName) {
  for (int i = 0; i < pNew->numVectorColumns; i++) {
    pNew->shadowVectorChunksNames[i] =
        sqlite3_mprintf("%s_vector_chunks%02d", tableName, i);
    if (!pNew->shadowVectorChunksNames[i]) return SQLITE_NOMEM;
#if SQLITE_VEC_ENABLE_RESCORE
    if (pNew->vector_columns[i].index_type == VEC0_INDEX_TYPE_RESCORE) {
      pNew->shadowRescoreChunksNames[i] =
          sqlite3_mprintf("%s_rescore_chunks%02d", tableName, i);
      pNew->shadowRescoreVectorsNames[i] =
          sqlite3_mprintf("%s_rescore_vectors%02d", tableName, i);
      if (!pNew->shadowRescoreChunksNames[i] ||
          !pNew->shadowRescoreVectorsNames[i]) {
        return SQLITE_NOMEM;
      }
    }
#endif
#if SQLITE_VEC_ENABLE_DISKANN
    if (pNew->vector_columns[i].index_type == VEC0_INDEX_TYPE_DISKANN) {
      pNew->shadowVectorsNames[i] =
          sqlite3_mprintf("%s_vectors%02d", tableName, i);
      pNew->shadowDiskannNodesNames[i] =
          sqlite3_mprintf("%s_diskann_nodes%02d", tableName, i);
      if (!pNew->shadowVectorsNames[i] || !pNew->shadowDiskannNodesNames[i]) {
        return SQLITE_NOMEM;
      }
    }
#endif
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
    if (pNew->vector_columns[i].index_type == VEC0_INDEX_TYPE_IVF) {
      pNew->shadowIvfCellsNames[i] =
          sqlite3_mprintf("%s_ivf_cells%02d", tableName, i);
      if (!pNew->shadowIvfCellsNames[i]) return SQLITE_NOMEM;
    }
#endif
  }
  for (int i = 0; i < pNew->numMetadataColumns; i++) {
    pNew->shadowMetadataChunksNames[i] =
        sqlite3_mprintf("%s_metadatachunks%02d", tableName, i);
    if (!pNew->shadowMetadataChunksNames[i]) return SQLITE_NOMEM;
  }
  return SQLITE_OK;
}

static int vec0_init_seed_info_table(sqlite3 *db, vec0_vtab *pNew,
                                     char **pzErr) {
  sqlite3_stmt *stmt = NULL;
  char *zSeedInfo = sqlite3_mprintf(
      "INSERT INTO " VEC0_SHADOW_INFO_NAME "(key, value) VALUES "
      "(?1, ?2), (?3, ?4), (?5, ?6), (?7, ?8) ",
      pNew->schemaName, pNew->tableName);
  if (!zSeedInfo) return SQLITE_NOMEM;
  int rc = sqlite3_prepare_v2(db, zSeedInfo, -1, &stmt, NULL);
  sqlite3_free(zSeedInfo);
  if (rc != SQLITE_OK) {
    sqlite3_finalize(stmt);
    *pzErr = sqlite3_mprintf("Could not seed '_info' shadow table: %s",
                             sqlite3_errmsg(db));
    return SQLITE_ERROR;
  }
  sqlite3_bind_text(stmt, 1, "CREATE_VERSION", -1, SQLITE_STATIC);
  sqlite3_bind_text(stmt, 2, SQLITE_VEC_VERSION, -1, SQLITE_STATIC);
  sqlite3_bind_text(stmt, 3, "CREATE_VERSION_MAJOR", -1, SQLITE_STATIC);
  sqlite3_bind_int(stmt, 4, SQLITE_VEC_VERSION_MAJOR);
  sqlite3_bind_text(stmt, 5, "CREATE_VERSION_MINOR", -1, SQLITE_STATIC);
  sqlite3_bind_int(stmt, 6, SQLITE_VEC_VERSION_MINOR);
  sqlite3_bind_text(stmt, 7, "CREATE_VERSION_PATCH", -1, SQLITE_STATIC);
  sqlite3_bind_int(stmt, 8, SQLITE_VEC_VERSION_PATCH);
  if (sqlite3_step(stmt) != SQLITE_DONE) {
    sqlite3_finalize(stmt);
    *pzErr = sqlite3_mprintf("Could not seed '_info' shadow table: %s",
                             sqlite3_errmsg(db));
    return SQLITE_ERROR;
  }
  sqlite3_finalize(stmt);

#if SQLITE_VEC_ENABLE_DISKANN
  for (int i = 0; i < pNew->numVectorColumns; i++) {
    if (pNew->vector_columns[i].index_type != VEC0_INDEX_TYPE_DISKANN) continue;
    char *key = sqlite3_mprintf("diskann_medoid_%02d", i);
    char *zInsert = sqlite3_mprintf(
        "INSERT INTO " VEC0_SHADOW_INFO_NAME "(key, value) VALUES (?1, ?2)",
        pNew->schemaName, pNew->tableName);
    rc = sqlite3_prepare_v2(db, zInsert, -1, &stmt, NULL);
    sqlite3_free(zInsert);
    if (rc != SQLITE_OK) {
      sqlite3_free(key);
      sqlite3_finalize(stmt);
      return SQLITE_ERROR;
    }
    sqlite3_bind_text(stmt, 1, key, -1, sqlite3_free);
    sqlite3_bind_null(stmt, 2);
    if (sqlite3_step(stmt) != SQLITE_DONE) {
      sqlite3_finalize(stmt);
      return SQLITE_ERROR;
    }
    sqlite3_finalize(stmt);
  }
#endif
  return SQLITE_OK;
}

#if SQLITE_VEC_ENABLE_DISKANN
static int vec0_init_create_diskann_tables(sqlite3 *db, vec0_vtab *pNew, int i,
                                           char **pzErr) {
  char desc[64];
  snprintf(desc, sizeof(desc), "'_vectors%02d' shadow table", i);
  if (vec0_exec_ddl(
          db,
          sqlite3_mprintf("CREATE TABLE " VEC0_SHADOW_VECTORS_N_NAME
                          " (rowid INTEGER PRIMARY KEY, vector BLOB NOT NULL);",
                          pNew->schemaName, pNew->tableName, i),
          pzErr, desc) != SQLITE_OK) {
    return SQLITE_ERROR;
  }
  snprintf(desc, sizeof(desc), "'_diskann_nodes%02d' shadow table", i);
  if (vec0_exec_ddl(
          db,
          sqlite3_mprintf("CREATE TABLE " VEC0_SHADOW_DISKANN_NODES_N_NAME
                          " (rowid INTEGER PRIMARY KEY, "
                          "neighbors_validity BLOB NOT NULL, "
                          "neighbor_ids BLOB NOT NULL, "
                          "neighbor_quantized_vectors BLOB NOT NULL);",
                          pNew->schemaName, pNew->tableName, i),
          pzErr, desc) != SQLITE_OK) {
    return SQLITE_ERROR;
  }
  snprintf(desc, sizeof(desc), "'_diskann_buffer%02d' shadow table", i);
  return vec0_exec_ddl(
      db,
      sqlite3_mprintf("CREATE TABLE " VEC0_SHADOW_DISKANN_BUFFER_N_NAME
                      " (rowid INTEGER PRIMARY KEY, vector BLOB NOT NULL);",
                      pNew->schemaName, pNew->tableName, i),
      pzErr, desc);
}
#endif

static int vec0_init_create_index_shadow_tables(sqlite3 *db, vec0_vtab *pNew,
                                                char **pzErr) {
  char desc[64];
  for (int i = 0; i < pNew->numVectorColumns; i++) {
    if (vec0_column_in_chunks(pNew, i)) {
      snprintf(desc, sizeof(desc), "'_vector_chunks%02d' shadow table", i);
      if (vec0_exec_ddl(db,
                        sqlite3_mprintf(VEC0_SHADOW_VECTOR_N_CREATE,
                                        pNew->schemaName, pNew->tableName, i),
                        pzErr, desc) != SQLITE_OK) {
        return SQLITE_ERROR;
      }
    }
#if SQLITE_VEC_ENABLE_HNSW
    if (pNew->vector_columns[i].index_type == VEC0_INDEX_TYPE_HNSW &&
        hnsw_create_shadow_tables(pNew, i) != SQLITE_OK) {
      *pzErr = sqlite3_mprintf(
          "Could not create HNSW shadow tables for column %d", i);
      return SQLITE_ERROR;
    }
#endif
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
    if (pNew->vector_columns[i].index_type == VEC0_INDEX_TYPE_IVF &&
        ivf_create_shadow_tables(pNew, i) != SQLITE_OK) {
      *pzErr = sqlite3_mprintf(
          "Could not create IVF shadow tables for column %d", i);
      return SQLITE_ERROR;
    }
#endif
#if SQLITE_VEC_ENABLE_DISKANN
    if (pNew->vector_columns[i].index_type == VEC0_INDEX_TYPE_DISKANN &&
        vec0_init_create_diskann_tables(db, pNew, i, pzErr) != SQLITE_OK) {
      return SQLITE_ERROR;
    }
#endif
  }
#if SQLITE_VEC_ENABLE_RESCORE
  if (rescore_create_tables(pNew, db, pzErr) != SQLITE_OK) {
    return SQLITE_ERROR;
  }
#endif
  return SQLITE_OK;
}

static int vec0_init_create_meta_and_aux_tables(sqlite3 *db, vec0_vtab *pNew,
                                                char **pzErr) {
  char desc[64];
  for (int i = 0; i < pNew->numMetadataColumns; i++) {
    snprintf(desc, sizeof(desc), "'_metata_chunks%02d' shadow table", i);
    if (vec0_exec_ddl(
            db,
            sqlite3_mprintf("CREATE TABLE " VEC0_SHADOW_METADATA_N_NAME
                            "(rowid PRIMARY KEY, data BLOB NOT NULL);",
                            pNew->schemaName, pNew->tableName, i),
            pzErr, desc) != SQLITE_OK) {
      return SQLITE_ERROR;
    }
    if (pNew->metadata_columns[i].kind == VEC0_METADATA_COLUMN_KIND_TEXT) {
      snprintf(desc, sizeof(desc), "'_metadatatext%02d' shadow table", i);
      if (vec0_exec_ddl(
              db,
              sqlite3_mprintf("CREATE TABLE " VEC0_SHADOW_METADATA_TEXT_DATA_NAME
                              "(rowid PRIMARY KEY, data TEXT);",
                              pNew->schemaName, pNew->tableName, i),
              pzErr, desc) != SQLITE_OK) {
        return SQLITE_ERROR;
      }
    }
  }
  if (pNew->numAuxiliaryColumns > 0 && !pNew->storage) {
    sqlite3_str *s = sqlite3_str_new(NULL);
    sqlite3_str_appendf(s,
                        "CREATE TABLE " VEC0_SHADOW_AUXILIARY_NAME
                        "( rowid integer PRIMARY KEY ",
                        pNew->schemaName, pNew->tableName);
    for (int i = 0; i < pNew->numAuxiliaryColumns; i++) {
      sqlite3_str_appendf(s, ", value%02d", i);
    }
    sqlite3_str_appendall(s, ")");
    if (vec0_exec_ddl(db, sqlite3_str_finish(s), pzErr,
                      "auxiliary shadow table") != SQLITE_OK) {
      return SQLITE_ERROR;
    }
  }
  return SQLITE_OK;
}

static int vec0_init_create_shadow_tables(sqlite3 *db, vec0_vtab *pNew,
                                          char **pzErr) {
  if (vec0_exec_ddl(
          db,
          sqlite3_mprintf("CREATE TABLE " VEC0_SHADOW_INFO_NAME
                          " (key text primary key, value any)",
                          pNew->schemaName, pNew->tableName),
          pzErr, "'_info' shadow table") != SQLITE_OK) {
    return SQLITE_ERROR;
  }
  if (vec0_init_seed_info_table(db, pNew, pzErr) != SQLITE_OK) {
    return SQLITE_ERROR;
  }

  char *zCreateShadowChunks = NULL;
  if (pNew->numPartitionColumns) {
    sqlite3_str *s = sqlite3_str_new(NULL);
    sqlite3_str_appendf(s, "CREATE TABLE " VEC0_SHADOW_CHUNKS_NAME "(",
                        pNew->schemaName, pNew->tableName);
    sqlite3_str_appendall(
        s, "chunk_id INTEGER PRIMARY KEY AUTOINCREMENT,size INTEGER NOT NULL,");
    sqlite3_str_appendall(s, "sequence_id integer,");
    for (int i = 0; i < pNew->numPartitionColumns; i++) {
      sqlite3_str_appendf(s, "partition%02d,", i);
    }
    sqlite3_str_appendall(s, "validity BLOB NOT NULL, rowids BLOB NOT NULL);");
    zCreateShadowChunks = sqlite3_str_finish(s);
  } else {
    zCreateShadowChunks = sqlite3_mprintf(VEC0_SHADOW_CHUNKS_CREATE,
                                          pNew->schemaName, pNew->tableName);
  }
  if (vec0_exec_ddl(db, zCreateShadowChunks, pzErr, "'_chunks' shadow table") !=
      SQLITE_OK) {
    return SQLITE_ERROR;
  }

  char *zCreateShadowRowids = sqlite3_mprintf(
      pNew->pkIsText ? VEC0_SHADOW_ROWIDS_CREATE_PK_TEXT
                     : VEC0_SHADOW_ROWIDS_CREATE_BASIC,
      pNew->schemaName, pNew->tableName);
  if (vec0_exec_ddl(db, zCreateShadowRowids, pzErr, "'_rowids' shadow table") !=
      SQLITE_OK) {
    return SQLITE_ERROR;
  }
  if (vec0_init_create_index_shadow_tables(db, pNew, pzErr) != SQLITE_OK) {
    return SQLITE_ERROR;
  }
  return vec0_init_create_meta_and_aux_tables(db, pNew, pzErr);
}

static int vec0_init(sqlite3 *db, void *pAux, int argc, const char *const *argv,
                     sqlite3_vtab **ppVtab, char **pzErr, bool isCreate) {
  UNUSED_PARAMETER(pAux);
  vec0_vtab *pNew = sqlite3_malloc(sizeof(*pNew));
  if (pNew == 0)
    return SQLITE_NOMEM;
  memset(pNew, 0, sizeof(*pNew));

  struct Vec0InitOptions opt;
  memset(&opt, 0, sizeof(opt));
  opt.chunk_size = -1;
  opt.pkColumnType = SQLITE_INTEGER;

  for (int i = 3; i < argc; i++) {
    if (vec0_init_parse_arg(pNew, &opt, argv[i], pzErr) != SQLITE_OK) {
      goto error;
    }
  }

  if (opt.chunk_size < 0) {
    opt.chunk_size = 1024;
  }
  if (vec0_init_validate_index_compat(pNew, pzErr) != SQLITE_OK) {
    goto error;
  }

  const char *schemaName = argv[1];
  const char *tableName = argv[2];
  if (vec0_init_resolve_command_column(db, pNew, schemaName, tableName,
                                       isCreate, pzErr) != SQLITE_OK) {
    goto error;
  }
  if (vec0_init_declare_vtab(db, pNew, &opt, tableName, pzErr) != SQLITE_OK) {
    goto error;
  }

  pNew->db = db;
  pNew->pkIsText = opt.pkColumnType == SQLITE_TEXT;
  pNew->schemaName = sqlite3_mprintf("%s", schemaName);
  pNew->tableName = sqlite3_mprintf("%s", tableName);
  pNew->shadowRowidsName = sqlite3_mprintf("%s_rowids", tableName);
  pNew->shadowChunksName = sqlite3_mprintf("%s_chunks", tableName);
  if (!pNew->schemaName || !pNew->tableName || !pNew->shadowRowidsName ||
      !pNew->shadowChunksName) {
    goto error;
  }

  if (vec0_init_open_storage(db, pNew, opt.storageName, opt.storageUri,
                             isCreate, pzErr) != SQLITE_OK) {
    goto error;
  }
  if (vec0_init_shadow_names(pNew, tableName) != SQLITE_OK) {
    goto error;
  }
  pNew->chunk_size = opt.chunk_size;
  pNew->zoneMaps = opt.zoneMaps;

  if (isCreate &&
      vec0_init_create_shadow_tables(db, pNew, pzErr) != SQLITE_OK) {
    goto error;
  }

  sqlite3_free(opt.storageName);
  sqlite3_free(opt.storageUri);
  *ppVtab = (sqlite3_vtab *)pNew;
  return SQLITE_OK;

error:
  sqlite3_free(opt.storageName);
  sqlite3_free(opt.storageUri);
  vec0_free(pNew);
  sqlite3_free(pNew);
  return SQLITE_ERROR;
}

static int vec0Create(sqlite3 *db, void *pAux, int argc,
                      const char *const *argv, sqlite3_vtab **ppVtab,
                      char **pzErr) {
  return vec0_init(db, pAux, argc, argv, ppVtab, pzErr, true);
}
static int vec0Connect(sqlite3 *db, void *pAux, int argc,
                       const char *const *argv, sqlite3_vtab **ppVtab,
                       char **pzErr) {
  return vec0_init(db, pAux, argc, argv, ppVtab, pzErr, false);
}

static int vec0Disconnect(sqlite3_vtab *pVtab) {
  vec0_vtab *p = (vec0_vtab *)pVtab;
  vec0_free(p);
  sqlite3_free(p);
  return SQLITE_OK;
}
static int vec0Destroy(sqlite3_vtab *pVtab) {
  vec0_vtab *p = (vec0_vtab *)pVtab;
  sqlite3_stmt *stmt = NULL;
  int rc;
  const char *zSql;

  // Free up any sqlite3_stmt, otherwise DROPs on those tables will fail
  vec0_free_resources(p);

  // Let providers refuse DROP before schema changes can invalidate pending state.
  if (p->storage) {
    rc = vec0_storage_error(p, p->storage->xDestroy(p->storageHandle));
    if (rc != SQLITE_OK) goto done;
  }

  // TODO(test) later: can't evidence-of here, bc always gives "SQL logic error" instead of
  // provided error
  zSql = sqlite3_mprintf("DROP TABLE " VEC0_SHADOW_CHUNKS_NAME, p->schemaName,
                         p->tableName);
  rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, 0);
  sqlite3_free((void *)zSql);
  if ((rc != SQLITE_OK) || (sqlite3_step(stmt) != SQLITE_DONE)) {
    rc = SQLITE_ERROR;
    vtab_set_error(pVtab, "could not drop chunks shadow table");
    goto done;
  }
  sqlite3_finalize(stmt);

  zSql = sqlite3_mprintf("DROP TABLE " VEC0_SHADOW_INFO_NAME, p->schemaName,
                         p->tableName);
  rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, 0);
  sqlite3_free((void *)zSql);
  if ((rc != SQLITE_OK) || (sqlite3_step(stmt) != SQLITE_DONE)) {
    rc = SQLITE_ERROR;
    vtab_set_error(pVtab, "could not drop info shadow table");
    goto done;
  }
  sqlite3_finalize(stmt);

  zSql = sqlite3_mprintf("DROP TABLE " VEC0_SHADOW_ROWIDS_NAME, p->schemaName,
                         p->tableName);
  rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, 0);
  sqlite3_free((void *)zSql);
  if ((rc != SQLITE_OK) || (sqlite3_step(stmt) != SQLITE_DONE)) {
    rc = SQLITE_ERROR;
    goto done;
  }
  sqlite3_finalize(stmt);

  for (int i = 0; i < p->numVectorColumns; i++) {
#if SQLITE_VEC_ENABLE_DISKANN
    if (p->vector_columns[i].index_type == VEC0_INDEX_TYPE_DISKANN) {
      // Drop DiskANN shadow tables
      zSql = sqlite3_mprintf("DROP TABLE IF EXISTS " VEC0_SHADOW_VECTORS_N_NAME,
                             p->schemaName, p->tableName, i);
      if (zSql) {
        rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, 0);
        sqlite3_free((void *)zSql);
        if ((rc != SQLITE_OK) || (sqlite3_step(stmt) != SQLITE_DONE)) {
          rc = SQLITE_ERROR;
          goto done;
        }
        sqlite3_finalize(stmt);
      }
      zSql = sqlite3_mprintf("DROP TABLE IF EXISTS " VEC0_SHADOW_DISKANN_NODES_N_NAME,
                             p->schemaName, p->tableName, i);
      if (zSql) {
        rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, 0);
        sqlite3_free((void *)zSql);
        if ((rc != SQLITE_OK) || (sqlite3_step(stmt) != SQLITE_DONE)) {
          rc = SQLITE_ERROR;
          goto done;
        }
        sqlite3_finalize(stmt);
      }
      zSql = sqlite3_mprintf("DROP TABLE IF EXISTS " VEC0_SHADOW_DISKANN_BUFFER_N_NAME,
                             p->schemaName, p->tableName, i);
      if (zSql) {
        rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, 0);
        sqlite3_free((void *)zSql);
        if ((rc != SQLITE_OK) || (sqlite3_step(stmt) != SQLITE_DONE)) {
          rc = SQLITE_ERROR;
          goto done;
        }
        sqlite3_finalize(stmt);
      }
      continue;
    }
#endif
    // Non-FLAT columns (rescore, IVF, DiskANN) don't use _vector_chunks
    if (!vec0_column_in_chunks(p, i))
      continue;
    zSql = sqlite3_mprintf("DROP TABLE \"%w\".\"%w\"", p->schemaName,
                           p->shadowVectorChunksNames[i]);
    rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, 0);
    sqlite3_free((void *)zSql);
    if ((rc != SQLITE_OK) || (sqlite3_step(stmt) != SQLITE_DONE)) {
      rc = SQLITE_ERROR;
      goto done;
    }
    sqlite3_finalize(stmt);
  }

  stmt = NULL;
#if SQLITE_VEC_ENABLE_RESCORE
  rc = rescore_drop_tables(p);
  if (rc != SQLITE_OK) {
    goto done;
  }
#endif

#if SQLITE_VEC_ENABLE_HNSW
  for (int i = 0; i < p->numVectorColumns; i++) {
    if (p->vector_columns[i].index_type != VEC0_INDEX_TYPE_HNSW) continue;
    hnsw_drop_shadow_tables(p, i);
  }
#endif

#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  // Drop IVF shadow tables
  for (int i = 0; i < p->numVectorColumns; i++) {
    if (p->vector_columns[i].index_type != VEC0_INDEX_TYPE_IVF) continue;
    ivf_drop_shadow_tables(p, i);
  }
#endif

  if (!p->storage && p->numAuxiliaryColumns > 0) {
    zSql = sqlite3_mprintf("DROP TABLE " VEC0_SHADOW_AUXILIARY_NAME, p->schemaName, p->tableName);
    rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, 0);
    sqlite3_free((void *)zSql);
    if ((rc != SQLITE_OK) || (sqlite3_step(stmt) != SQLITE_DONE)) {
      rc = SQLITE_ERROR;
      goto done;
    }
    sqlite3_finalize(stmt);
  }


  for (int i = 0; i < p->numMetadataColumns; i++) {
    zSql = sqlite3_mprintf("DROP TABLE " VEC0_SHADOW_METADATA_N_NAME, p->schemaName,p->tableName, i);
    rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, 0);
    sqlite3_free((void *)zSql);
    if ((rc != SQLITE_OK) || (sqlite3_step(stmt) != SQLITE_DONE)) {
      rc = SQLITE_ERROR;
      goto done;
    }
    sqlite3_finalize(stmt);

    if(p->metadata_columns[i].kind == VEC0_METADATA_COLUMN_KIND_TEXT) {
      zSql = sqlite3_mprintf("DROP TABLE " VEC0_SHADOW_METADATA_TEXT_DATA_NAME, p->schemaName,p->tableName, i);
      rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, 0);
      sqlite3_free((void *)zSql);
      if ((rc != SQLITE_OK) || (sqlite3_step(stmt) != SQLITE_DONE)) {
        rc = SQLITE_ERROR;
        goto done;
      }
      sqlite3_finalize(stmt);
    }
  }

  stmt = NULL;
  rc = SQLITE_OK;

done:
  sqlite3_finalize(stmt);
  // SQLite retains the vtab when xDestroy fails; its state must remain usable.
  if (rc == SQLITE_OK) {
    vec0_free(p);
    sqlite3_free(p);
  }
  return rc;
}

static int vec0Open(sqlite3_vtab *p, sqlite3_vtab_cursor **ppCursor) {
  UNUSED_PARAMETER(p);
  vec0_cursor *pCur;
  pCur = sqlite3_malloc(sizeof(*pCur));
  if (pCur == 0)
    return SQLITE_NOMEM;
  memset(pCur, 0, sizeof(*pCur));
  *ppCursor = &pCur->base;
  return SQLITE_OK;
}

static int vec0Close(sqlite3_vtab_cursor *cur) {
  vec0_cursor *pCur = (vec0_cursor *)cur;
  vec0_cursor_clear(pCur);
  sqlite3_free(pCur);
  return SQLITE_OK;
}

// All the different type of "values" provided to argv/argc in vec0Filter.
// These enums denote the use and purpose of all of them.
typedef enum  {
  // If any values are updated, please update the ARCHITECTURE.md docs accordingly!

  // ~~~ KNN QUERIES ~~~ //
  VEC0_IDXSTR_KIND_KNN_MATCH = '{',
  VEC0_IDXSTR_KIND_KNN_K = '}',
  // argv[i] is the OFFSET of a LIMIT-sourced KNN query (`LIMIT n OFFSET m`):
  // vec0 fetches n + m rows and SQLite skips the first m (omit = 0).
  VEC0_IDXSTR_KIND_KNN_OFFSET = '(',
  VEC0_IDXSTR_KIND_KNN_ROWID_IN = '[',
  // argv[i] is a constraint on a PARTITON KEY column in a KNN query
  // 
  VEC0_IDXSTR_KIND_KNN_PARTITON_CONSTRAINT = ']',

  // argv[i] is a constraint on the distance column in a KNN query
  VEC0_IDXSTR_KIND_KNN_DISTANCE_CONSTRAINT = '*',

  // ~~~ POINT QUERIES ~~~ //
  VEC0_IDXSTR_KIND_POINT_ID = '!',

  // ~~~ ??? ~~~ //
  VEC0_IDXSTR_KIND_METADATA_CONSTRAINT = '&',
  VEC0_IDXSTR_KIND_KNN_MMR_LAMBDA = '#',
} vec0_idxstr_kind;

// The different SQLITE_INDEX_CONSTRAINT values that vec0 partition key columns
// support, but as characters that fit nicely in idxstr.
typedef enum  {
  // If any values are updated, please update the ARCHITECTURE.md docs accordingly!

  // Equality constraint on a PARTITON KEY column, ex `user_id = 123`
  VEC0_PARTITION_OPERATOR_EQ = 'a',
  
  // "Greater than" constraint on a PARTITON KEY column, ex `year > 2024`
  VEC0_PARTITION_OPERATOR_GT = 'b',
  
  // "Less than or equal to" constraint on a PARTITON KEY column, ex `year <= 2024`
  VEC0_PARTITION_OPERATOR_LE = 'c',

  // "Less than" constraint on a PARTITON KEY column, ex `year < 2024`
  VEC0_PARTITION_OPERATOR_LT = 'd',
  
  // "Greater than or equal to" constraint on a PARTITON KEY column, ex `year >= 2024`
  VEC0_PARTITION_OPERATOR_GE = 'e',
  
  // "Not equal to" constraint on a PARTITON KEY column, ex `year != 2024`
  VEC0_PARTITION_OPERATOR_NE = 'f',

  // All-at-once IN constraint, ex `year IN (2023, 2024)`.
  VEC0_PARTITION_OPERATOR_IN = 'g',
} vec0_partition_operator;
typedef enum  {
  VEC0_METADATA_OPERATOR_EQ = 'a',
  VEC0_METADATA_OPERATOR_GT = 'b',
  VEC0_METADATA_OPERATOR_LE = 'c',
  VEC0_METADATA_OPERATOR_LT = 'd',
  VEC0_METADATA_OPERATOR_GE = 'e',
  VEC0_METADATA_OPERATOR_NE = 'f',
  VEC0_METADATA_OPERATOR_IN = 'g',
} vec0_metadata_operator;


typedef enum {

  VEC0_DISTANCE_CONSTRAINT_GT = 'a',
  VEC0_DISTANCE_CONSTRAINT_GE = 'b',
  VEC0_DISTANCE_CONSTRAINT_LT = 'c',
  VEC0_DISTANCE_CONSTRAINT_LE = 'd',
} vec0_distance_constraint_operator;

/**
 * Whether constraint i is an argument of a KNN query: a MATCH on a vector
 * column, or `k` or a hidden parameter column declared after it. Filters on
 * rowid, partition key, metadata and distance columns are not;
 * ARCHITECTURE.md's idxStr section says why they are left to the plan.
 */
static int vec0_constraint_is_knn_argument(vec0_vtab *p,
                                           sqlite3_index_info *pIdxInfo,
                                           int i) {
  int iColumn = pIdxInfo->aConstraint[i].iColumn;
  int op = pIdxInfo->aConstraint[i].op;
  if (op == SQLITE_INDEX_CONSTRAINT_MATCH) {
    return vec0_column_idx_is_vector(p, iColumn);
  }
  if (op == SQLITE_INDEX_CONSTRAINT_LIMIT ||
      op == SQLITE_INDEX_CONSTRAINT_OFFSET) {
    return 1;
  }
  return op == SQLITE_INDEX_CONSTRAINT_EQ && iColumn >= vec0_column_k_idx(p);
}

/**
 * @brief Test a single distance value against every distance constraint
 *        encoded in idxStr.
 *
 * vec0BestIndex() sets aConstraintUsage[].omit = 1 on `distance` constraints,
 * which promises SQLite that the vtab applies them itself. Every KNN
 * implementation (FLAT, rescore, IVF, ...) MUST therefore route its candidate
 * distances through this predicate, otherwise the WHERE clause is silently
 * dropped from the query plan and never re-checked by SQLite.
 *
 * @param distance - candidate distance to test
 * @param idxStr - the xBestIndex/xFilter idxStr
 * @param argc, argv - xFilter arguments, parallel to the idxStr entries
 * @returns 1 if the distance satisfies all constraints, 0 otherwise.
 */
static int vec0_distance_constraints_satisfied(f32 distance, const char *idxStr,
                                               int argc,
                                               sqlite3_value **argv) {
  for (int i = 0; i < argc; i++) {
    int idx = 1 + (i * 4);
    if (idxStr[idx + 0] != VEC0_IDXSTR_KIND_KNN_DISTANCE_CONSTRAINT) {
      continue;
    }
    // TODO casts f64 to f32, is that a problem?
    f32 target = (f32)sqlite3_value_double(argv[i]);
    switch ((vec0_distance_constraint_operator)idxStr[idx + 1]) {
    case VEC0_DISTANCE_CONSTRAINT_GT:
      if (!(distance > target))
        return 0;
      break;
    case VEC0_DISTANCE_CONSTRAINT_GE:
      if (!(distance >= target))
        return 0;
      break;
    case VEC0_DISTANCE_CONSTRAINT_LT:
      if (!(distance < target))
        return 0;
      break;
    case VEC0_DISTANCE_CONSTRAINT_LE:
      if (!(distance <= target))
        return 0;
      break;
    }
  }
  return 1;
}

/**
 * Return 1 if idxStr/argc contains any lower-bound distance predicate (`>` or
 * `>=`). Storage providers whose xSearch ABI cannot enforce lower bounds before
 * top-k selection must fall back to xScan so closer ineligible rows do not
 * crowd out qualifying matches.
 */
static int vec0_has_lower_bound_distance_constraint(const char *idxStr,
                                                    int argc) {
  for (int i = 0; i < argc; i++) {
    int idx = 1 + (i * 4);
    if (idxStr[idx + 0] != VEC0_IDXSTR_KIND_KNN_DISTANCE_CONSTRAINT) {
      continue;
    }
    vec0_distance_constraint_operator op =
        (vec0_distance_constraint_operator)idxStr[idx + 1];
    if (op == VEC0_DISTANCE_CONSTRAINT_GT ||
        op == VEC0_DISTANCE_CONSTRAINT_GE) {
      return 1;
    }
  }
  return 0;
}

/**
 * Drop the rows of an index backend's KNN result that fail the query's
 * `distance` constraints, keeping the order. vec0BestIndex() omits these
 * constraints from the plan, so SQLite will not re-check them.
 */
static void vec0_knn_apply_distance_constraints(struct vec0_query_knn_data *knn,
                                                const char *idxStr, int argc,
                                                sqlite3_value **argv) {
  i64 kept = 0;
  for (i64 j = 0; j < knn->k_used; j++) {
    if (!vec0_distance_constraints_satisfied(knn->distances[j], idxStr, argc, argv))
      continue;
    knn->rowids[kept] = knn->rowids[j];
    knn->distances[kept] = knn->distances[j];
    kept++;
  }
  knn->k = kept;
  knn->k_used = kept;
}

struct Vec0BestIndexTerms {
  int iMatchTerm;
  int iMatchVectorTerm;
  int iLimitTerm;
  int iOffsetTerm;
  int iRowidTerm;
  int iKTerm;
  int exact;
  int iMmrLambdaTerm;
  int iRowidInTerm;
  int hasAuxConstraint;
};

static int vec0_best_index_has_unusable_knn_arg(vec0_vtab *p,
                                                sqlite3_index_info *pIdxInfo) {
  for (int i = 0; i < pIdxInfo->nConstraint; i++) {
    if (pIdxInfo->aConstraint[i].op == SQLITE_INDEX_CONSTRAINT_MATCH &&
        vec0_column_idx_is_vector(p, pIdxInfo->aConstraint[i].iColumn)) {
      for (int j = 0; j < pIdxInfo->nConstraint; j++) {
        if (!pIdxInfo->aConstraint[j].usable &&
            vec0_constraint_is_knn_argument(p, pIdxInfo, j)) {
          return 1;
        }
      }
      break;
    }
  }
  return 0;
}

static int vec0_best_index_classify_eq(sqlite3_vtab *pVTab, vec0_vtab *p,
                                       int i, int iColumn, u8 vtabIn,
                                       struct Vec0BestIndexTerms *t) {
  if (iColumn == VEC0_COLUMN_ID) {
    if (vtabIn) {
      if (t->iRowidInTerm != -1) {
        vtab_set_error(pVTab, "only 1 'rowid in (..)' operator is allowed in "
                              "a single vec0 query");
        return SQLITE_ERROR;
      }
      t->iRowidInTerm = i;
    } else {
      t->iRowidTerm = i;
    }
  } else if (p->exact_columns && iColumn == vec0_exact_k_idx(p)) {
    if (t->iKTerm >= 0 || vtabIn) {
      vtab_set_error(pVTab, "Provide only one exact_k value and omit k");
      return SQLITE_ERROR;
    }
    t->iKTerm = i;
    t->exact = 1;
  } else if (iColumn == vec0_column_k_idx(p)) {
    if (t->exact) {
      vtab_set_error(pVTab, "Cannot combine k and exact_k");
      return SQLITE_ERROR;
    }
    t->iKTerm = i;
  } else if (iColumn == vec0_column_mmr_lambda_idx(p)) {
    t->iMmrLambdaTerm = i;
  }
  return SQLITE_OK;
}

static int vec0_best_index_scan_constraints(sqlite3_vtab *pVTab, vec0_vtab *p,
                                            sqlite3_index_info *pIdxInfo,
                                            struct Vec0BestIndexTerms *t) {
  t->iMatchTerm = -1;
  t->iMatchVectorTerm = -1;
  t->iLimitTerm = -1;
  t->iOffsetTerm = -1;
  t->iRowidTerm = -1;
  t->iKTerm = -1;
  t->exact = 0;
  t->iMmrLambdaTerm = -1;
  t->iRowidInTerm = -1;
  t->hasAuxConstraint = 0;

  if (vec0_best_index_has_unusable_knn_arg(p, pIdxInfo)) {
    return SQLITE_CONSTRAINT;
  }

  for (int i = 0; i < pIdxInfo->nConstraint; i++) {
    u8 vtabIn = 0;
#if COMPILER_SUPPORTS_VTAB_IN
    if (sqlite3_libversion_number() >= 3038000) {
      vtabIn = sqlite3_vtab_in(pIdxInfo, i, -1);
    }
#endif
    if (!pIdxInfo->aConstraint[i].usable) continue;

    int iColumn = pIdxInfo->aConstraint[i].iColumn;
    int op = pIdxInfo->aConstraint[i].op;

    if (p->exact_columns && iColumn == vec0_exact_k_idx(p) &&
        op != SQLITE_INDEX_CONSTRAINT_EQ) {
      vtab_set_error(pVTab, "Use exact_k = ? with MATCH");
      return SQLITE_ERROR;
    }
    if (op == SQLITE_INDEX_CONSTRAINT_LIMIT) {
      t->iLimitTerm = i;
    } else if (op == SQLITE_INDEX_CONSTRAINT_OFFSET) {
      t->iOffsetTerm = i;
    } else {
      if (op == SQLITE_INDEX_CONSTRAINT_MATCH &&
          vec0_column_idx_is_vector(p, iColumn)) {
        if (t->iMatchTerm > -1) {
          vtab_set_error(
              pVTab, "only 1 MATCH operator is allowed in a single vec0 query");
          return SQLITE_ERROR;
        }
        t->iMatchTerm = i;
        t->iMatchVectorTerm = vec0_column_idx_to_vector_idx(p, iColumn);
      } else if (op == SQLITE_INDEX_CONSTRAINT_EQ) {
        if (vec0_best_index_classify_eq(pVTab, p, i, iColumn, vtabIn, t) !=
            SQLITE_OK) {
          return SQLITE_ERROR;
        }
      }
      if (vec0_column_idx_is_auxiliary(p, iColumn)) {
        t->hasAuxConstraint = 1;
      }
    }
  }
  return SQLITE_OK;
}

static int vec0_best_index_append_partition_constraints(
    vec0_vtab *p, sqlite3_index_info *pIdxInfo, sqlite3_str *idxStr,
    int *pArgvIndex) {
  for (int i = 0; i < pIdxInfo->nConstraint; i++) {
    if (!pIdxInfo->aConstraint[i].usable) continue;
    int iColumn = pIdxInfo->aConstraint[i].iColumn;
    int op = pIdxInfo->aConstraint[i].op;
    if (op == SQLITE_INDEX_CONSTRAINT_LIMIT ||
        op == SQLITE_INDEX_CONSTRAINT_OFFSET ||
        !vec0_column_idx_is_partition(p, iColumn)) {
      continue;
    }
    char value = 0;
    switch (op) {
    case SQLITE_INDEX_CONSTRAINT_EQ:
      value = VEC0_PARTITION_OPERATOR_EQ;
#if COMPILER_SUPPORTS_VTAB_IN
      if (sqlite3_libversion_number() >= 3038000 &&
          sqlite3_vtab_in(pIdxInfo, i, -1)) {
        if (sqlite3_stricmp(sqlite3_vtab_collation(pIdxInfo, i), "BINARY") != 0) {
          vtab_set_error(&p->base, "KNN partition key IN requires BINARY collation");
          return SQLITE_ERROR;
        }
        sqlite3_vtab_in(pIdxInfo, i, 1);
        value = VEC0_PARTITION_OPERATOR_IN;
      }
#endif
      break;
    case SQLITE_INDEX_CONSTRAINT_GT: value = VEC0_PARTITION_OPERATOR_GT; break;
    case SQLITE_INDEX_CONSTRAINT_LE: value = VEC0_PARTITION_OPERATOR_LE; break;
    case SQLITE_INDEX_CONSTRAINT_LT: value = VEC0_PARTITION_OPERATOR_LT; break;
    case SQLITE_INDEX_CONSTRAINT_GE: value = VEC0_PARTITION_OPERATOR_GE; break;
    case SQLITE_INDEX_CONSTRAINT_NE: value = VEC0_PARTITION_OPERATOR_NE; break;
    }
    if (value) {
      int partition_idx = vec0_column_idx_to_partition_idx(p, iColumn);
      pIdxInfo->aConstraintUsage[i].argvIndex = (*pArgvIndex)++;
      pIdxInfo->aConstraintUsage[i].omit = 1;
      sqlite3_str_appendchar(idxStr, 1,
                             VEC0_IDXSTR_KIND_KNN_PARTITON_CONSTRAINT);
      sqlite3_str_appendchar(idxStr, 1, 'A' + partition_idx);
      sqlite3_str_appendchar(idxStr, 1, value);
      sqlite3_str_appendchar(idxStr, 1, '_');
    }
  }
  return SQLITE_OK;
}

static int vec0_metadata_constraint_op(sqlite3_vtab *pVTab, vec0_vtab *p,
                                       sqlite3_index_info *pIdxInfo, int i,
                                       int metadata_idx, int op, char *outVal) {
  char value = 0;
  switch (op) {
  case SQLITE_INDEX_CONSTRAINT_EQ: {
#if COMPILER_SUPPORTS_VTAB_IN
    int vtabIn = (sqlite3_libversion_number() >= 3038000)
                     ? sqlite3_vtab_in(pIdxInfo, i, -1)
                     : 0;
    if (vtabIn) {
      vec0_metadata_column_kind kind = p->metadata_columns[metadata_idx].kind;
      if (kind == VEC0_METADATA_COLUMN_KIND_FLOAT ||
          kind == VEC0_METADATA_COLUMN_KIND_BOOLEAN) {
        vtab_set_error(pVTab, "'xxx in (...)' is only available on INTEGER "
                              "or TEXT metadata columns.");
        return SQLITE_ERROR;
      }
      value = VEC0_METADATA_OPERATOR_IN;
      sqlite3_vtab_in(pIdxInfo, i, 1);
      break;
    }
#endif
    value = VEC0_PARTITION_OPERATOR_EQ;
    break;
  }
  case SQLITE_INDEX_CONSTRAINT_GT: value = VEC0_METADATA_OPERATOR_GT; break;
  case SQLITE_INDEX_CONSTRAINT_LE: value = VEC0_METADATA_OPERATOR_LE; break;
  case SQLITE_INDEX_CONSTRAINT_LT: value = VEC0_METADATA_OPERATOR_LT; break;
  case SQLITE_INDEX_CONSTRAINT_GE: value = VEC0_METADATA_OPERATOR_GE; break;
  case SQLITE_INDEX_CONSTRAINT_NE: value = VEC0_METADATA_OPERATOR_NE; break;
  default:
    vtab_set_error(
        pVTab,
        "An illegal WHERE constraint was provided on a vec0 metadata column in a KNN query. "
        "Only one of EQUALS, GREATER_THAN, LESS_THAN_OR_EQUAL, LESS_THAN, GREATER_THAN_OR_EQUAL, NOT_EQUALS is allowed.");
    return SQLITE_ERROR;
  }
  *outVal = value;
  return SQLITE_OK;
}

static int vec0_best_index_append_metadata_constraints(
    sqlite3_vtab *pVTab, vec0_vtab *p, sqlite3_index_info *pIdxInfo,
    sqlite3_str *idxStr, int *pArgvIndex) {
  for (int i = 0; i < pIdxInfo->nConstraint; i++) {
    if (!pIdxInfo->aConstraint[i].usable) continue;
    int iColumn = pIdxInfo->aConstraint[i].iColumn;
    int op = pIdxInfo->aConstraint[i].op;
    if (op == SQLITE_INDEX_CONSTRAINT_LIMIT ||
        op == SQLITE_INDEX_CONSTRAINT_OFFSET ||
        !vec0_column_idx_is_metadata(p, iColumn)) {
      continue;
    }
    int metadata_idx = vec0_column_idx_to_metadata_idx(p, iColumn);
    char value = 0;
    if (vec0_metadata_constraint_op(pVTab, p, pIdxInfo, i, metadata_idx, op,
                                    &value) != SQLITE_OK) {
      return SQLITE_ERROR;
    }
    if (p->metadata_columns[metadata_idx].kind ==
            VEC0_METADATA_COLUMN_KIND_BOOLEAN &&
        value != VEC0_METADATA_OPERATOR_EQ &&
        value != VEC0_METADATA_OPERATOR_NE) {
      vtab_set_error(pVTab, "ONLY EQUALS (=) or NOT_EQUALS (!=) operators are "
                            "allowed on boolean metadata columns.");
      return SQLITE_ERROR;
    }
    pIdxInfo->aConstraintUsage[i].argvIndex = (*pArgvIndex)++;
    pIdxInfo->aConstraintUsage[i].omit = 1;
    sqlite3_str_appendchar(idxStr, 1, VEC0_IDXSTR_KIND_METADATA_CONSTRAINT);
    sqlite3_str_appendchar(idxStr, 1, 'A' + metadata_idx);
    sqlite3_str_appendchar(idxStr, 1, value);
    sqlite3_str_appendchar(idxStr, 1, '_');
  }
  return SQLITE_OK;
}

static int vec0_best_index_append_distance_constraints(
    sqlite3_vtab *pVTab, vec0_vtab *p, sqlite3_index_info *pIdxInfo,
    sqlite3_str *idxStr, int *pArgvIndex) {
  for (int i = 0; i < pIdxInfo->nConstraint; i++) {
    if (!pIdxInfo->aConstraint[i].usable) continue;
    int iColumn = pIdxInfo->aConstraint[i].iColumn;
    int op = pIdxInfo->aConstraint[i].op;
    if (op == SQLITE_INDEX_CONSTRAINT_LIMIT ||
        op == SQLITE_INDEX_CONSTRAINT_OFFSET ||
        vec0_column_distance_idx(p) != iColumn) {
      continue;
    }
    char value = 0;
    switch (op) {
    case SQLITE_INDEX_CONSTRAINT_GT: value = VEC0_DISTANCE_CONSTRAINT_GT; break;
    case SQLITE_INDEX_CONSTRAINT_GE: value = VEC0_DISTANCE_CONSTRAINT_GE; break;
    case SQLITE_INDEX_CONSTRAINT_LT: value = VEC0_DISTANCE_CONSTRAINT_LT; break;
    case SQLITE_INDEX_CONSTRAINT_LE: value = VEC0_DISTANCE_CONSTRAINT_LE; break;
    default:
      vtab_set_error(
          pVTab,
          "Illegal WHERE constraint on distance column in a KNN query. "
          "Only one of GT, GE, LT, LE constraints are allowed.");
      return SQLITE_ERROR;
    }
    pIdxInfo->aConstraintUsage[i].argvIndex = (*pArgvIndex)++;
    pIdxInfo->aConstraintUsage[i].omit = 1;
    sqlite3_str_appendchar(idxStr, 1, VEC0_IDXSTR_KIND_KNN_DISTANCE_CONSTRAINT);
    sqlite3_str_appendchar(idxStr, 1, value);
    sqlite3_str_appendchar(idxStr, 1, '_');
    sqlite3_str_appendchar(idxStr, 1, '_');
  }
  return SQLITE_OK;
}

static int vec0_best_index_validate_knn(sqlite3_vtab *pVTab, vec0_vtab *p,
                                        sqlite3_index_info *pIdxInfo,
                                        const struct Vec0BestIndexTerms *t) {
  if (t->exact) {
    if (pIdxInfo->nOrderBy &&
        (pIdxInfo->nOrderBy != 1 || pIdxInfo->aOrderBy[0].desc ||
         pIdxInfo->aOrderBy[0].iColumn != vec0_exact_rank_idx(p))) {
      vtab_set_error(pVTab, "Use ORDER BY exact_rank ASC with exact_k");
      return SQLITE_ERROR;
    }
    for (int i = 0; i < pIdxInfo->nConstraint; i++) {
      if (!pIdxInfo->aConstraint[i].usable) continue;
      if (i == t->iMatchTerm || i == t->iKTerm || i == t->iRowidInTerm)
        continue;
      // SQLite folds IN (?) into equality. With an explicit IN list,
      // leave lookup equalities to SQLite after the cutoff.
      if (i == t->iRowidTerm) continue;
      if (pIdxInfo->aConstraint[i].iColumn == VEC0_COLUMN_ID &&
          pIdxInfo->aConstraint[i].op == SQLITE_INDEX_CONSTRAINT_EQ)
        return SQLITE_CONSTRAINT;
      vtab_set_error(pVTab,
                     "exact_k supports only MATCH and one rowid IN or = filter");
      return SQLITE_ERROR;
    }
    return SQLITE_OK;
  }
  if (t->iLimitTerm < 0 && t->iKTerm < 0) {
    vtab_set_error(
        pVTab,
        "A LIMIT or 'k = ?' constraint is required on vec0 knn queries.");
    return SQLITE_ERROR;
  }
  if (t->iLimitTerm >= 0 && t->iKTerm >= 0) {
    vtab_set_error(pVTab, "Only LIMIT or 'k =?' can be provided, not both");
    return SQLITE_ERROR;
  }
  if (pIdxInfo->nOrderBy) {
    if (pIdxInfo->nOrderBy > 1) {
      vtab_set_error(pVTab, "Only a single 'ORDER BY distance' clause is "
                            "allowed on vec0 KNN queries");
      return SQLITE_ERROR;
    }
    if (pIdxInfo->aOrderBy[0].iColumn != vec0_column_distance_idx(p)) {
      vtab_set_error(pVTab,
                     "Only a single 'ORDER BY distance' clause is allowed on "
                     "vec0 KNN queries, not on other columns");
      return SQLITE_ERROR;
    }
    if (pIdxInfo->aOrderBy[0].desc) {
      vtab_set_error(
          pVTab, "Only ascending in ORDER BY distance clause is supported, "
                 "DESC is not supported yet.");
      return SQLITE_ERROR;
    }
  }
  if (t->hasAuxConstraint) {
    vtab_set_error(pVTab, "An illegal WHERE constraint was provided on a vec0 "
                          "auxiliary column in a KNN query.");
    return SQLITE_ERROR;
  }
  return SQLITE_OK;
}

static int vec0_best_index_build_knn(sqlite3_vtab *pVTab, vec0_vtab *p,
                                     sqlite3_index_info *pIdxInfo,
                                     const struct Vec0BestIndexTerms *t,
                                     sqlite3_str *idxStr) {
  int rc = vec0_best_index_validate_knn(pVTab, p, pIdxInfo, t);
  if (rc != SQLITE_OK) return rc;

  sqlite3_str_appendchar(idxStr, 1, VEC0_QUERY_PLAN_KNN);
  int argvIndex = 1;
  pIdxInfo->aConstraintUsage[t->iMatchTerm].argvIndex = argvIndex++;
  pIdxInfo->aConstraintUsage[t->iMatchTerm].omit = 1;
  sqlite3_str_appendchar(idxStr, 1, VEC0_IDXSTR_KIND_KNN_MATCH);
  sqlite3_str_appendall(idxStr, t->exact ? "R__" : "___");

  int kConstraint = (t->iLimitTerm >= 0) ? t->iLimitTerm : t->iKTerm;
  pIdxInfo->aConstraintUsage[kConstraint].argvIndex = argvIndex++;
  pIdxInfo->aConstraintUsage[kConstraint].omit = 1;
  sqlite3_str_appendchar(idxStr, 1, VEC0_IDXSTR_KIND_KNN_K);
  sqlite3_str_appendchar(idxStr, 3, '_');

  if (t->iLimitTerm >= 0 && t->iOffsetTerm >= 0) {
    pIdxInfo->aConstraintUsage[t->iOffsetTerm].argvIndex = argvIndex++;
    pIdxInfo->aConstraintUsage[t->iOffsetTerm].omit = 0;
    sqlite3_str_appendchar(idxStr, 1, VEC0_IDXSTR_KIND_KNN_OFFSET);
    sqlite3_str_appendchar(idxStr, 3, '_');
  }

#if COMPILER_SUPPORTS_VTAB_IN
  int singleton = t->exact && t->iRowidInTerm < 0 && t->iRowidTerm >= 0;
  int rowidTerm = singleton ? t->iRowidTerm : t->iRowidInTerm;
  if (rowidTerm >= 0) {
    if (!singleton) sqlite3_vtab_in(pIdxInfo, rowidTerm, 1);
    pIdxInfo->aConstraintUsage[rowidTerm].argvIndex = argvIndex++;
    pIdxInfo->aConstraintUsage[rowidTerm].omit = 1;
    sqlite3_str_appendchar(idxStr, 1, VEC0_IDXSTR_KIND_KNN_ROWID_IN);
    sqlite3_str_appendall(idxStr, singleton ? "=__" : "___");
  }
#endif

  rc = vec0_best_index_append_partition_constraints(p, pIdxInfo, idxStr, &argvIndex);
  if (rc != SQLITE_OK) return rc;
  if (vec0_best_index_append_metadata_constraints(pVTab, p, pIdxInfo, idxStr,
                                                  &argvIndex) != SQLITE_OK) {
    return SQLITE_ERROR;
  }
  if (vec0_best_index_append_distance_constraints(pVTab, p, pIdxInfo, idxStr,
                                                  &argvIndex) != SQLITE_OK) {
    return SQLITE_ERROR;
  }

  if (t->iMmrLambdaTerm >= 0) {
    pIdxInfo->aConstraintUsage[t->iMmrLambdaTerm].argvIndex = argvIndex++;
    pIdxInfo->aConstraintUsage[t->iMmrLambdaTerm].omit = 1;
    sqlite3_str_appendchar(idxStr, 1, VEC0_IDXSTR_KIND_KNN_MMR_LAMBDA);
    sqlite3_str_appendchar(idxStr, 3, '_');
  }

  pIdxInfo->idxNum = t->iMatchVectorTerm;
  pIdxInfo->estimatedCost = 30.0;
  pIdxInfo->estimatedRows = 10;
  return SQLITE_OK;
}

// Push at most one bound per side. SQLite rechecks the original predicates,
// including strict inequalities and any additional bounds.
static void vec0_plan_rowid_range(sqlite3_index_info *info, sqlite3_str *plan) {
  int lo = -1, hi = -1;
  for (int i = 0; i < info->nConstraint; i++) {
    const struct sqlite3_index_constraint *c = &info->aConstraint[i];
    if (!c->usable || c->iColumn != VEC0_COLUMN_ID) continue;
    if (c->op == SQLITE_INDEX_CONSTRAINT_GT || c->op == SQLITE_INDEX_CONSTRAINT_GE)
      lo = i;
    if (c->op == SQLITE_INDEX_CONSTRAINT_LT || c->op == SQLITE_INDEX_CONSTRAINT_LE)
      hi = i;
  }
  if (lo < 0 && hi < 0) return;
  int count = 0;
  if (lo >= 0) {
    info->aConstraintUsage[lo].argvIndex = ++count;
    sqlite3_str_appendall(plan, ">___");
  }
  if (hi >= 0) {
    info->aConstraintUsage[hi].argvIndex = ++count;
    sqlite3_str_appendall(plan, "<___");
  }
  // Estimate a quarter of the remaining rows per usable bound.
  int divisor = count == 2 ? 16 : 4;
  info->estimatedCost /= divisor;
  info->estimatedRows /= divisor;
}

static int vec0BestIndex(sqlite3_vtab *pVTab, sqlite3_index_info *pIdxInfo) {
  vec0_vtab *p = (vec0_vtab *)pVTab;
#ifdef SQLITE_VEC_DEBUG
  printf("pIdxInfo->nOrderBy=%d, pIdxInfo->nConstraint=%d\n", pIdxInfo->nOrderBy,
         pIdxInfo->nConstraint);
#endif
  struct Vec0BestIndexTerms t;
  int rc = vec0_best_index_scan_constraints(pVTab, p, pIdxInfo, &t);
  if (rc != SQLITE_OK) {
    return rc;
  }

  if (t.exact && t.iMatchTerm < 0) {
    vtab_set_error(pVTab, "exact_k requires MATCH");
    return SQLITE_ERROR;
  }
  sqlite3_str *idxStr = sqlite3_str_new(NULL);
  if (t.iMatchTerm >= 0) {
    rc = vec0_best_index_build_knn(pVTab, p, pIdxInfo, &t, idxStr);
    if (rc != SQLITE_OK) {
      sqlite3_free(sqlite3_str_finish(idxStr));
      return rc;
    }
  } else if (t.iRowidTerm >= 0) {
    sqlite3_str_appendchar(idxStr, 1, VEC0_QUERY_PLAN_POINT);
    pIdxInfo->aConstraintUsage[t.iRowidTerm].argvIndex = 1;
    pIdxInfo->aConstraintUsage[t.iRowidTerm].omit = 1;
    sqlite3_str_appendchar(idxStr, 1, VEC0_IDXSTR_KIND_POINT_ID);
    sqlite3_str_appendchar(idxStr, 3, '_');
    pIdxInfo->idxNum = pIdxInfo->colUsed;
    pIdxInfo->estimatedCost = 10.0;
    pIdxInfo->estimatedRows = 1;
  } else {
    sqlite3_str_appendchar(idxStr, 1, VEC0_QUERY_PLAN_FULLSCAN);
    pIdxInfo->estimatedCost = 3000000.0;
    pIdxInfo->estimatedRows = 100000;
    if (!p->pkIsText) vec0_plan_rowid_range(pIdxInfo, idxStr);
  }

  pIdxInfo->idxStr = sqlite3_str_finish(idxStr);
  if (pIdxInfo->idxStr) {
    pIdxInfo->needToFreeIdxStr = 1;
  }
  return SQLITE_OK;
}

// forward delcaration bc vec0Filter uses it
static int vec0Next(sqlite3_vtab_cursor *cur);

void merge_sorted_lists(f32 *a, i64 *a_rowids, i64 a_length, f32 *b,
                        i64 *b_rowids, i32 *b_top_idxs, i64 b_length, f32 *out,
                        i64 *out_rowids, i64 out_length, i64 *out_used) {
  // assert((a_length >= out_length) || (b_length >= out_length));
  i64 ptrA = 0;
  i64 ptrB = 0;
  for (int i = 0; i < out_length; i++) {
    if ((ptrA >= a_length) && (ptrB >= b_length)) {
      *out_used = i;
      return;
    }
    if (ptrA >= a_length) {
      out[i] = b[b_top_idxs[ptrB]];
      out_rowids[i] = b_rowids[b_top_idxs[ptrB]];
      ptrB++;
    } else if (ptrB >= b_length) {
      out[i] = a[ptrA];
      out_rowids[i] = a_rowids[ptrA];
      ptrA++;
    } else {
      // A NaN ranks after every number, as in min_idx()
      if (a[ptrA] <= b[b_top_idxs[ptrB]] || isnan(b[b_top_idxs[ptrB]])) {
        out[i] = a[ptrA];
        out_rowids[i] = a_rowids[ptrA];
        ptrA++;
      } else {
        out[i] = b[b_top_idxs[ptrB]];
        out_rowids[i] = b_rowids[b_top_idxs[ptrB]];
        ptrB++;
      }
    }
  }

  *out_used = out_length;
}

u8 *bitmap_new(i32 n) {
  assert(n % 8 == 0);
  u8 *p = sqlite3_malloc(n * sizeof(u8) / CHAR_BIT);
  if (p) {
    memset(p, 0, n * sizeof(u8) / CHAR_BIT);
  }
  return p;
}
u8 *bitmap_new_from(i32 n, u8 *from) {
  assert(n % 8 == 0);
  u8 *p = sqlite3_malloc(n * sizeof(u8) / CHAR_BIT);
  if (p) {
    memcpy(p, from, n / CHAR_BIT);
  }
  return p;
}

void bitmap_copy(u8 *base, u8 *from, i32 n) {
  assert(n % 8 == 0);
  memcpy(base, from, n / CHAR_BIT);
}

void bitmap_and_inplace(u8 *base, u8 *other, i32 n) {
  assert((n % 8) == 0);
  for (int i = 0; i < n / CHAR_BIT; i++) {
    base[i] = base[i] & other[i];
  }
}

void bitmap_set(u8 *bitmap, i32 position, int value) {
  if (value) {
    bitmap[position / CHAR_BIT] |= 1 << (position % CHAR_BIT);
  } else {
    bitmap[position / CHAR_BIT] &= ~(1 << (position % CHAR_BIT));
  }
}

int bitmap_get(u8 *bitmap, i32 position) {
  return (((bitmap[position / CHAR_BIT]) >> (position % CHAR_BIT)) & 1);
}

void bitmap_clear(u8 *bitmap, i32 n) {
  assert((n % 8) == 0);
  memset(bitmap, 0, n / CHAR_BIT);
}

void bitmap_fill(u8 *bitmap, i32 n) {
  assert((n % 8) == 0);
  memset(bitmap, 0xFF, n / CHAR_BIT);
}

int bitmap_any(u8 *bitmap, i32 n) {
  assert((n % 8) == 0);
  for (int i = 0; i < n / CHAR_BIT; i++) {
    if (bitmap[i]) {
      return 1;
    }
  }
  return 0;
}

/**
 * @brief Whether the candidate at index a ranks after the one at index b in
 * min_idx()'s order: by distance, a NaN distance after every number, and
 * between equal distances the smaller index after the larger.
 */
static int min_idx_after(const f32 *distances, i32 a, i32 b) {
  int a_nan = isnan(distances[a]), b_nan = isnan(distances[b]);
  if (a_nan != b_nan) {
    return a_nan;
  }
  if (!a_nan && distances[a] != distances[b]) {
    return distances[a] > distances[b];
  }
  return a < b;
}

/**
 * @brief Finds the k candidates with the smallest distances, and writes their
 * indices to out, nearest first. Equal distances keep the larger index first,
 * and a NaN distance ranks after every number.
 *
 * @param distances input f32 array of size n, the items to consider.
 * @param n: size of distances array.
 * @param candidates: bitmap of size n, the indices that may be chosen.
 * @param out: Output array of size k, will contain at most k element indicies
 * @param k: Size of output array
 * @param k_used: set to the number of indices written to out
 * @return int
 */
int min_idx(const f32 *distances, i32 n, u8 *candidates, i32 *out, i32 k,
            i32 *k_used) {
  assert(k > 0);
  assert(k <= n);

  // Max-heap: O(n log k) in a single pass.
  // out[0..heap_size-1] stores indices; heap ordered by min_idx_after()
  // so out[0] is always the index that ranks LAST in the top-k.
  int heap_size = 0;

  #define HEAP_SIFT_UP(pos) do {                          \
    int _c = (pos);                                       \
    while (_c > 0) {                                      \
      int _p = (_c - 1) / 2;                              \
      if (min_idx_after(distances, out[_c], out[_p])) {   \
        i32 _tmp = out[_p]; out[_p] = out[_c]; out[_c] = _tmp; \
        _c = _p;                                          \
      } else break;                                       \
    }                                                     \
  } while(0)

  #define HEAP_SIFT_DOWN(pos, sz) do {                    \
    int _p = (pos);                                       \
    for (;;) {                                            \
      int _l = 2*_p + 1, _r = 2*_p + 2, _largest = _p;  \
      if (_l < (sz) && min_idx_after(distances, out[_l], out[_largest])) \
        _largest = _l;                                    \
      if (_r < (sz) && min_idx_after(distances, out[_r], out[_largest])) \
        _largest = _r;                                    \
      if (_largest == _p) break;                          \
      i32 _tmp = out[_p]; out[_p] = out[_largest]; out[_largest] = _tmp; \
      _p = _largest;                                      \
    }                                                     \
  } while(0)

  for (int i = 0; i < n; i++) {
    if (!bitmap_get(candidates, i))
      continue;
    if (heap_size < k) {
      out[heap_size] = i;
      heap_size++;
      HEAP_SIFT_UP(heap_size - 1);
    } else if (min_idx_after(distances, out[0], i)) {
      out[0] = i;
      HEAP_SIFT_DOWN(0, heap_size);
    }
  }

  // Heapsort to produce ascending order.
  for (int i = heap_size - 1; i > 0; i--) {
    i32 tmp = out[0]; out[0] = out[i]; out[i] = tmp;
    HEAP_SIFT_DOWN(0, i);
  }

  #undef HEAP_SIFT_UP
  #undef HEAP_SIFT_DOWN

  *k_used = heap_size;
  return SQLITE_OK;
}

int vec0_get_metadata_text_long_value(
  vec0_vtab * p,
  sqlite3_stmt ** stmt,
  int metadata_idx,
  i64 rowid,
  int *n,
  char ** s) {
  int rc;
  if(!(*stmt)) {
    const char * zSql = sqlite3_mprintf("select data from " VEC0_SHADOW_METADATA_TEXT_DATA_NAME " where rowid = ?", p->schemaName, p->tableName, metadata_idx);
    if(!zSql) {
      rc = SQLITE_NOMEM;
      goto done;
    }
    rc = sqlite3_prepare_v2(p->db, zSql, -1, stmt, NULL);
    sqlite3_free( (void *) zSql);
    if(rc != SQLITE_OK) {
      goto done;
    }
  }

  sqlite3_reset(*stmt);
  sqlite3_bind_int64(*stmt, 1, rowid);
  rc = sqlite3_step(*stmt);
  if(rc != SQLITE_ROW) {
    rc = SQLITE_ERROR;
    goto done;
  }
  *s = (char *) sqlite3_column_text(*stmt, 0);
  *n = sqlite3_column_bytes(*stmt, 0);
  rc = SQLITE_OK;
  done:
    return rc;
}

#if COMPILER_SUPPORTS_VTAB_IN
static int vec0_chunks_append_partition_in(sqlite3_str *sql, int partition_idx,
                                           sqlite3_value *list, int *parameters) {
  sqlite3_str_appendf(sql, " partition%02d IN (", partition_idx);
  const char *parameter = "?";
  sqlite3_value *entry;
  int rc;
  for (rc = sqlite3_vtab_in_first(list, &entry); rc == SQLITE_OK && entry;
       rc = sqlite3_vtab_in_next(list, &entry)) {
    sqlite3_str_appendall(sql, parameter);
    (*parameters)++;
    parameter = ",?";
  }
  sqlite3_str_appendall(sql, ")");
  return rc == SQLITE_DONE ? SQLITE_OK : rc;
}

static int vec0_chunks_bind_partition_in(sqlite3_stmt *stmt, int *parameter,
                                         sqlite3_value *list) {
  sqlite3_value *entry;
  int rc;
  // Restart the list after preparing the statement, preserving SQLite values.
  for (rc = sqlite3_vtab_in_first(list, &entry); rc == SQLITE_OK && entry;
       rc = sqlite3_vtab_in_next(list, &entry)) {
    rc = sqlite3_bind_value(stmt, (*parameter)++, entry);
    if (rc != SQLITE_OK) return rc;
  }
  return rc == SQLITE_DONE ? SQLITE_OK : rc;
}
#endif

// A compact sorted allowlist can locate candidate chunks with one range seek.
// Holes and extra rows in those chunks still go through the membership bitmap.
static void vec0_chunks_restrict_ids(sqlite3_str *sql, vec0_vtab *p,
                                    const struct Array *ids, int hasWhere,
                                    int parameters) {
  if (!vec0_rowids_rank_exact(ids) || !ids->length) return;
  const i64 *rows = (const i64 *)ids->z;
  i64 lo = rows[0], hi = rows[ids->length - 1];
  // Unsigned subtraction covers the entire signed rowid domain.
  if ((uint64_t)hi - (uint64_t)lo >= 2 * ids->length) {
    if (parameters >= sqlite3_limit(p->db, SQLITE_LIMIT_VARIABLE_NUMBER, -1))
      return;
    sqlite3_str_appendall(sql, hasWhere ? " AND" : " WHERE");
    sqlite3_str_appendall(sql, " chunk_id = :gather_chunk");
    return;
  }
  sqlite3_str_appendf(sql, "%s chunk_id IN (SELECT chunk_id FROM "
                     VEC0_SHADOW_ROWIDS_NAME " WHERE rowid BETWEEN %lld AND %lld)",
                     hasWhere ? " AND" : " WHERE", p->schemaName, p->tableName,
                     (sqlite3_int64)lo, (sqlite3_int64)hi);
}

/**
 * @brief Create an iterator (sqlite3_stmt) over chunks with the given constraints
 *
 * Any VEC0_IDXSTR_KIND_KNN_PARTITON_CONSTRAINT values in idxStr/argv will be applied
 * as WHERE constraints in the underlying stmt SQL, and any consumer of the stmt
 * can freely step through the stmt with all constraints satisfied.
 *
 * @param p - vec0_vtab
 * @param idxStr - the xBestIndex/xFilter idxstr containing VEC0_IDXSTR values
 * @param argc, argv - constraint values from xFilter
 * @param gather - optional sorted internal rowids for wide cosine scans
 * @param outStmt - output sqlite3_stmt of chunks with all filters applied
 * @return int SQLITE_OK on success, error code otherwise
 */
static int vec0_chunks_iter(vec0_vtab *p, const char *idxStr, int argc,
                            sqlite3_value **argv, const struct Array *gather,
                            sqlite3_stmt **outStmt) {
  // always null terminated, enforced by SQLite
  int idxStrLength = strlen(idxStr);
  // "1" refers to the initial vec0_query_plan char, 4 is the number of chars per "element"
  int numValueEntries = (idxStrLength-1) / 4;
  assert(argc == numValueEntries);

  int rc;
  sqlite3_str * s = sqlite3_str_new(p->db);
  sqlite3_str_appendf(s, "select chunk_id, validity, rowids "
                         " from " VEC0_SHADOW_CHUNKS_NAME,
                         p->schemaName, p->tableName);

  int appendedWhere = 0, parameters = 0;
  for(int i = 0; i < numValueEntries; i++) {
    int idx = 1 + (i * 4);
    char kind = idxStr[idx + 0];
    if(kind != VEC0_IDXSTR_KIND_KNN_PARTITON_CONSTRAINT) {
      continue;
    }

    int partition_idx = idxStr[idx + 1] - 'A';
    int operator = idxStr[idx + 2];
    // idxStr[idx + 3] is just null, a '_' placeholder

    if(!appendedWhere) {
      sqlite3_str_appendall(s, " WHERE ");
      appendedWhere = 1;
    }else {
      sqlite3_str_appendall(s, " AND ");
    }
    if (operator != VEC0_PARTITION_OPERATOR_IN) parameters++;
    switch(operator) {
     case VEC0_PARTITION_OPERATOR_EQ:
      sqlite3_str_appendf(s, " partition%02d = ? ", partition_idx);
      break;
     case VEC0_PARTITION_OPERATOR_GT:
      sqlite3_str_appendf(s, " partition%02d > ? ", partition_idx);
      break;
     case VEC0_PARTITION_OPERATOR_LE:
      sqlite3_str_appendf(s, " partition%02d <= ? ", partition_idx);
      break;
     case VEC0_PARTITION_OPERATOR_LT:
      sqlite3_str_appendf(s, " partition%02d < ? ", partition_idx);
      break;
     case VEC0_PARTITION_OPERATOR_GE:
      sqlite3_str_appendf(s, " partition%02d >= ? ", partition_idx);
      break;
     case VEC0_PARTITION_OPERATOR_NE:
      sqlite3_str_appendf(s, " partition%02d != ? ", partition_idx);
      break;
#if COMPILER_SUPPORTS_VTAB_IN
     case VEC0_PARTITION_OPERATOR_IN:
      rc = vec0_chunks_append_partition_in(s, partition_idx, argv[i], &parameters);
      if (rc != SQLITE_OK) {
        sqlite3_free(sqlite3_str_finish(s));
        return rc;
      }
      break;
#endif
     default: {
      char * zSql = sqlite3_str_finish(s);
      sqlite3_free(zSql);
      return SQLITE_ERROR;
     }

    }

  }

  if (gather) vec0_chunks_restrict_ids(s, p, gather, appendedWhere, parameters);
  rc = sqlite3_str_errcode(s);
  char *zSql = sqlite3_str_finish(s);
  if (rc != SQLITE_OK) return rc;
  if (!zSql) {
    return SQLITE_NOMEM;
  }

  rc = sqlite3_prepare_v2(p->db, zSql, -1, outStmt, NULL);
  sqlite3_free(zSql);
  if(rc != SQLITE_OK) {
    return rc;
  }

  int n = 1;
  for(int i = 0; i < numValueEntries; i++) {
    int idx = 1 + (i * 4);
    char kind = idxStr[idx + 0];
    if(kind != VEC0_IDXSTR_KIND_KNN_PARTITON_CONSTRAINT) {
      continue;
    }
#if COMPILER_SUPPORTS_VTAB_IN
    if (idxStr[idx + 2] == VEC0_PARTITION_OPERATOR_IN) {
      rc = vec0_chunks_bind_partition_in(*outStmt, &n, argv[i]);
    } else
#endif
    {
      rc = sqlite3_bind_value(*outStmt, n++, argv[i]);
    }
    if (rc != SQLITE_OK) return rc;
  }

  return rc;
}

// a single `xxx in (...)` constraint on a metadata column. TEXT or INTEGER only for now.
struct Vec0MetadataIn{
  // index of argv[i]` the constraint is on
  int argv_idx;
  // metadata column index of the constraint, derived from idxStr + argv_idx
  int metadata_idx;
  // array of the copied `(...)` values from sqlite3_vtab_in_first()/sqlite3_vtab_in_next()
  struct Array array;
};

// Array elements for `xxx in (...)` values for a text column. basically just a string
struct Vec0MetadataInTextEntry {
  int n;
  char * zString;
};


int vec0_metadata_filter_text(vec0_vtab * p, sqlite3_value * value, const void * buffer, int size, vec0_metadata_operator op, u8* b, int metadata_idx, int chunk_rowid, struct Array * aMetadataIn, int argv_idx) {
  int rc;
  sqlite3_stmt * stmt = NULL;
  i64 * rowids = NULL;
  sqlite3_blob * rowidsBlob;
  const char * sTarget = (const char *) sqlite3_value_text(value);
  int nTarget = sqlite3_value_bytes(value);


  // TODO(perf): only text metadata news the rowids BLOB. Make it so that
  // rowids BLOB is re-used when multiple fitlers on text columns,
  // ex "name BETWEEN 'a' and 'b'""
  rc = sqlite3_blob_open(p->db, p->schemaName, p->shadowChunksName, "rowids", chunk_rowid, 0, &rowidsBlob);
  if(rc != SQLITE_OK) {
    return rc;
  }
  assert(sqlite3_blob_bytes(rowidsBlob) % sizeof(i64) == 0);
  assert((sqlite3_blob_bytes(rowidsBlob) / sizeof(i64)) == size);

  rowids = sqlite3_malloc(sqlite3_blob_bytes(rowidsBlob));
  if(!rowids) {
    sqlite3_blob_close(rowidsBlob);
    return SQLITE_NOMEM;
  }

  rc = sqlite3_blob_read(rowidsBlob, rowids, sqlite3_blob_bytes(rowidsBlob), 0);
  if(rc != SQLITE_OK) {
    sqlite3_blob_close(rowidsBlob);
    return rc;
  }
  sqlite3_blob_close(rowidsBlob);

  switch(op) {
    int nPrefix;
    char * sPrefix;
    char *sFull;
    int nFull;
    u8 * view;
    case VEC0_METADATA_OPERATOR_EQ: {
      for(int i = 0; i < size; i++) {
        view = &((u8*) buffer)[i * VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH];
        nPrefix = ((int*) view)[0];
        sPrefix = (char *) &view[4];

        // for EQ the text lengths must match
        if(nPrefix != nTarget) {
          bitmap_set(b, i, 0);
          continue;
        }
        int cmpPrefix = strncmp(sPrefix, sTarget, min(nPrefix, VEC0_METADATA_TEXT_VIEW_DATA_LENGTH));

        // for short strings, use the prefix comparison direclty
        if(nPrefix <= VEC0_METADATA_TEXT_VIEW_DATA_LENGTH) {
          bitmap_set(b, i, cmpPrefix == 0);
          continue;
        }
        // for EQ on longs strings, the prefix must match
        if(cmpPrefix) {
          bitmap_set(b, i, 0);
          continue;
        }
        // consult the full string
        rc = vec0_get_metadata_text_long_value(p, &stmt, metadata_idx, rowids[i], &nFull, &sFull);
        if(rc != SQLITE_OK) {
          goto done;
        }
        if(nPrefix != nFull) {
          rc = SQLITE_ERROR;
          goto done;
        }
        bitmap_set(b, i, strncmp(sFull, sTarget, nFull) == 0);
      }
      break;
    }
    case VEC0_METADATA_OPERATOR_NE: {
      for(int i = 0; i < size; i++) {
        view = &((u8*) buffer)[i * VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH];
        nPrefix = ((int*) view)[0];
        sPrefix = (char *) &view[4];

        // for NE if text lengths dont match, it never will
        if(nPrefix != nTarget) {
          bitmap_set(b, i, 1);
          continue;
        }

        int cmpPrefix = strncmp(sPrefix, sTarget, min(nPrefix, VEC0_METADATA_TEXT_VIEW_DATA_LENGTH));

        // for short strings, use the prefix comparison direclty
        if(nPrefix <= VEC0_METADATA_TEXT_VIEW_DATA_LENGTH) {
          bitmap_set(b, i, cmpPrefix != 0);
          continue;
        }
        // for NE on longs strings, if prefixes dont match, then long string wont
        if(cmpPrefix) {
          bitmap_set(b, i, 1);
          continue;
        }
        // consult the full string
        rc = vec0_get_metadata_text_long_value(p, &stmt, metadata_idx, rowids[i], &nFull, &sFull);
        if(rc != SQLITE_OK) {
          goto done;
        }
        if(nPrefix != nFull) {
          rc = SQLITE_ERROR;
          goto done;
        }
        bitmap_set(b, i, strncmp(sFull, sTarget, nFull) != 0);
      }
      break;
    }
    case VEC0_METADATA_OPERATOR_GT: {
      for(int i = 0; i < size; i++) {
        view = &((u8*) buffer)[i * VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH];
        nPrefix = ((int*) view)[0];
        sPrefix = (char *) &view[4];
        int cmpPrefix = strncmp(sPrefix, sTarget, min(min(nPrefix, VEC0_METADATA_TEXT_VIEW_DATA_LENGTH), nTarget));

        if(nPrefix < VEC0_METADATA_TEXT_VIEW_DATA_LENGTH) {
          // if prefix match, check which is longer
          if(cmpPrefix == 0) {
            bitmap_set(b, i, nPrefix > nTarget);
          }
          else {
            bitmap_set(b, i, cmpPrefix > 0);
          }
          continue;
        }
        // TODO(perf): may not need to compare full text in some cases

        rc = vec0_get_metadata_text_long_value(p, &stmt, metadata_idx, rowids[i], &nFull, &sFull);
        if(rc != SQLITE_OK) {
          goto done;
        }
        if(nPrefix != nFull) {
          rc = SQLITE_ERROR;
          goto done;
        }
        bitmap_set(b, i, strncmp(sFull, sTarget, nFull) > 0);
      }
      break;
    }
    case VEC0_METADATA_OPERATOR_GE: {
      for(int i = 0; i < size; i++) {
        view = &((u8*) buffer)[i * VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH];
        nPrefix = ((int*) view)[0];
        sPrefix = (char *) &view[4];
        int cmpPrefix = strncmp(sPrefix, sTarget, min(min(nPrefix, VEC0_METADATA_TEXT_VIEW_DATA_LENGTH), nTarget));

        if(nPrefix < VEC0_METADATA_TEXT_VIEW_DATA_LENGTH) {
          // if prefix match, check which is longer
          if(cmpPrefix == 0) {
            bitmap_set(b, i, nPrefix >= nTarget);
          }
          else {
            bitmap_set(b, i, cmpPrefix >= 0);
          }
          continue;
        }
        // TODO(perf): may not need to compare full text in some cases

        rc = vec0_get_metadata_text_long_value(p, &stmt, metadata_idx, rowids[i], &nFull, &sFull);
        if(rc != SQLITE_OK) {
          goto done;
        }
        if(nPrefix != nFull) {
          rc = SQLITE_ERROR;
          goto done;
        }
        bitmap_set(b, i, strncmp(sFull, sTarget, nFull) >= 0);
      }
      break;
    }
    case VEC0_METADATA_OPERATOR_LE: {
      for(int i = 0; i < size; i++) {
        view = &((u8*) buffer)[i * VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH];
        nPrefix = ((int*) view)[0];
        sPrefix = (char *) &view[4];
        int cmpPrefix = strncmp(sPrefix, sTarget, min(min(nPrefix, VEC0_METADATA_TEXT_VIEW_DATA_LENGTH), nTarget));

        if(nPrefix < VEC0_METADATA_TEXT_VIEW_DATA_LENGTH) {
          // if prefix match, check which is longer
          if(cmpPrefix == 0) {
            bitmap_set(b, i, nPrefix <= nTarget);
          }
          else {
            bitmap_set(b, i, cmpPrefix <= 0);
          }
          continue;
        }
        // TODO(perf): may not need to compare full text in some cases

        rc = vec0_get_metadata_text_long_value(p, &stmt, metadata_idx, rowids[i], &nFull, &sFull);
        if(rc != SQLITE_OK) {
          goto done;
        }
        if(nPrefix != nFull) {
          rc = SQLITE_ERROR;
          goto done;
        }
        bitmap_set(b, i, strncmp(sFull, sTarget, nFull) <= 0);
      }
      break;
    }
    case VEC0_METADATA_OPERATOR_LT: {
      for(int i = 0; i < size; i++) {
        view = &((u8*) buffer)[i * VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH];
        nPrefix = ((int*) view)[0];
        sPrefix = (char *) &view[4];
        int cmpPrefix = strncmp(sPrefix, sTarget, min(min(nPrefix, VEC0_METADATA_TEXT_VIEW_DATA_LENGTH), nTarget));

        if(nPrefix < VEC0_METADATA_TEXT_VIEW_DATA_LENGTH) {
          // if prefix match, check which is longer
          if(cmpPrefix == 0) {
            bitmap_set(b, i, nPrefix < nTarget);
          }
          else {
            bitmap_set(b, i, cmpPrefix < 0);
          }
          continue;
        }
        // TODO(perf): may not need to compare full text in some cases

        rc = vec0_get_metadata_text_long_value(p, &stmt, metadata_idx, rowids[i], &nFull, &sFull);
        if(rc != SQLITE_OK) {
          goto done;
        }
        if(nPrefix != nFull) {
          rc = SQLITE_ERROR;
          goto done;
        }
        bitmap_set(b, i, strncmp(sFull, sTarget, nFull) < 0);
      }
      break;
    }

    case VEC0_METADATA_OPERATOR_IN: {
      int metadataInIdx = -1;
      for(size_t i = 0; i < aMetadataIn->length; i++) {
        struct Vec0MetadataIn * metadataIn = &(((struct Vec0MetadataIn *) aMetadataIn->z)[i]);
        if(metadataIn->argv_idx == argv_idx) {
          metadataInIdx = i;
          break;
        }
      }
      if(metadataInIdx < 0) {
        rc = SQLITE_ERROR;
        goto done;
      }

      struct Vec0MetadataIn * metadataIn = &((struct Vec0MetadataIn *) aMetadataIn->z)[metadataInIdx];
      struct Array * aTarget = &(metadataIn->array);


      int nPrefix;
      char * sPrefix;
      char *sFull;
      int nFull;
      u8 * view;
      for(int i = 0; i < size; i++) {
        view = &((u8*) buffer)[i * VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH];
        nPrefix = ((int*) view)[0];
        sPrefix = (char *) &view[4];
        for(size_t target_idx = 0; target_idx < aTarget->length; target_idx++) {
          struct Vec0MetadataInTextEntry * entry = &(((struct Vec0MetadataInTextEntry*)aTarget->z)[target_idx]);
          if(entry->n != nPrefix) {
            continue;
          }
          int cmpPrefix = strncmp(sPrefix, entry->zString, min(nPrefix, VEC0_METADATA_TEXT_VIEW_DATA_LENGTH));
          if(nPrefix <= VEC0_METADATA_TEXT_VIEW_DATA_LENGTH) {
            if(cmpPrefix == 0) {
              bitmap_set(b, i, 1);
              break;
            }
            continue;
          }
          if(cmpPrefix) {
            continue;
          }

          rc = vec0_get_metadata_text_long_value(p, &stmt, metadata_idx, rowids[i], &nFull, &sFull);
          if(rc != SQLITE_OK) {
            goto done;
          }
          if(nPrefix != nFull) {
            rc = SQLITE_ERROR;
            goto done;
          }
          if(strncmp(sFull, entry->zString, nFull) == 0) {
            bitmap_set(b, i, 1);
            break;
          }
        }
      }
      break;
    }

  }
  rc = SQLITE_OK;

  done:
    sqlite3_finalize(stmt);
    sqlite3_free(rowids);
    return rc;

}

/**
 * @brief Fill in bitmap of chunk values, whether or not the values match a metadata constraint
 *
 * @param p vec0_vtab
 * @param metadata_idx index of the metatadata column to perfrom constraints on
 * @param value sqlite3_value of the constraints value
 * @param blob sqlite3_blob that is already opened on the metdata column's shadow chunk table
 * @param chunk_rowid rowid of the chunk to calculate on
 * @param b pre-allocated and zero'd out bitmap to write results to
 * @param size size of the chunk
 * @return int SQLITE_OK on success, error code otherwise
 */
int vec0_set_metadata_filter_bitmap(
  vec0_vtab *p,
  int metadata_idx,
  vec0_metadata_operator op,
  sqlite3_value * value,
  sqlite3_blob * blob,
  i64 chunk_rowid,
  u8* b,
  int size,
  struct Array * aMetadataIn, int argv_idx) {
  // TODO: shouldn't this skip in-valid entries from the chunk's  validity bitmap?

  int rc;
  rc = sqlite3_blob_reopen(blob, chunk_rowid);
  if(rc != SQLITE_OK) {
    return rc;
  }

  vec0_metadata_column_kind kind = p->metadata_columns[metadata_idx].kind;
  int szMatch = 0;
  int blobSize = sqlite3_blob_bytes(blob);
  switch(kind) {
    case VEC0_METADATA_COLUMN_KIND_BOOLEAN: {
      szMatch = blobSize == size / CHAR_BIT;
      break;
    }
    case VEC0_METADATA_COLUMN_KIND_INTEGER: {
      szMatch = blobSize == size * sizeof(i64);
      break;
    }
    case VEC0_METADATA_COLUMN_KIND_FLOAT: {
      szMatch = blobSize == size * sizeof(double);
      break;
    }
    case VEC0_METADATA_COLUMN_KIND_TEXT: {
      szMatch = blobSize == size * VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH;
      break;
    }
  }
  if(!szMatch) {
    return SQLITE_ERROR;
  }
  void * buffer = sqlite3_malloc(blobSize);
  if(!buffer) {
    return SQLITE_NOMEM;
  }
  rc = sqlite3_blob_read(blob, buffer, blobSize, 0);
  if(rc != SQLITE_OK) {
    goto done;
  }
  switch(kind) {
    case VEC0_METADATA_COLUMN_KIND_BOOLEAN: {
      int target = sqlite3_value_int(value);
      if( (target && op == VEC0_METADATA_OPERATOR_EQ) || (!target && op == VEC0_METADATA_OPERATOR_NE)) {
        for(int i = 0; i < size; i++) { bitmap_set(b, i, bitmap_get((u8*) buffer, i)); }
      }
      else {
        for(int i = 0; i < size; i++) { bitmap_set(b, i, !bitmap_get((u8*) buffer, i)); }
      }
      break;
    }
    case VEC0_METADATA_COLUMN_KIND_INTEGER: {
      i64 * array = (i64*) buffer;
      i64 target = sqlite3_value_int64(value);
      switch(op) {
        case VEC0_METADATA_OPERATOR_EQ: {
          for(int i = 0; i < size; i++) { bitmap_set(b, i, array[i] == target); }
          break;
        }
        case VEC0_METADATA_OPERATOR_GT: {
          for(int i = 0; i < size; i++) { bitmap_set(b, i, array[i] > target); }
          break;
        }
        case VEC0_METADATA_OPERATOR_LE: {
          for(int i = 0; i < size; i++) { bitmap_set(b, i, array[i] <= target); }
          break;
        }
        case VEC0_METADATA_OPERATOR_LT: {
          for(int i = 0; i < size; i++) { bitmap_set(b, i, array[i] < target); }
          break;
        }
        case VEC0_METADATA_OPERATOR_GE: {
          for(int i = 0; i < size; i++) { bitmap_set(b, i, array[i] >= target); }
          break;
        }
        case VEC0_METADATA_OPERATOR_NE: {
          for(int i = 0; i < size; i++) { bitmap_set(b, i, array[i] != target); }
          break;
        }
        case VEC0_METADATA_OPERATOR_IN: {
          int metadataInIdx = -1;
          for(size_t i = 0; i < aMetadataIn->length; i++) {
            struct Vec0MetadataIn * metadataIn = &((struct Vec0MetadataIn *) aMetadataIn->z)[i];
            if(metadataIn->argv_idx == argv_idx) {
              metadataInIdx = i;
              break;
            }
          }
          if(metadataInIdx < 0) {
            rc = SQLITE_ERROR;
            goto done;
          }
          struct Vec0MetadataIn * metadataIn = &((struct Vec0MetadataIn *) aMetadataIn->z)[metadataInIdx];
          struct Array * aTarget = &(metadataIn->array);

          // the list was sorted when vec0Filter_knn read it, as a
          // `rowid in (...)` list is
          for(int i = 0; i < size; i++) {
            if(bsearch(&array[i], aTarget->z, aTarget->length, sizeof(i64), _cmp)) {
              bitmap_set(b, i, 1);
            }
          }
          break;
        }
      }
      break;
    }
    case VEC0_METADATA_COLUMN_KIND_FLOAT: {
      double * array = (double*) buffer;
      double target = sqlite3_value_double(value);
      switch(op) {
        case VEC0_METADATA_OPERATOR_EQ: {
          for(int i = 0; i < size; i++) { bitmap_set(b, i, array[i] == target); }
          break;
        }
        case VEC0_METADATA_OPERATOR_GT: {
          for(int i = 0; i < size; i++) { bitmap_set(b, i, array[i] > target); }
          break;
        }
        case VEC0_METADATA_OPERATOR_LE: {
          for(int i = 0; i < size; i++) { bitmap_set(b, i, array[i] <= target); }
          break;
        }
        case VEC0_METADATA_OPERATOR_LT: {
          for(int i = 0; i < size; i++) { bitmap_set(b, i, array[i] < target); }
          break;
        }
        case VEC0_METADATA_OPERATOR_GE: {
          for(int i = 0; i < size; i++) { bitmap_set(b, i, array[i] >= target); }
          break;
        }
        case VEC0_METADATA_OPERATOR_NE: {
          for(int i = 0; i < size; i++) { bitmap_set(b, i, array[i] != target); }
          break;
        }
        case VEC0_METADATA_OPERATOR_IN: {
          // should never be reached
          break;
        }
      }
      break;
    }
    case VEC0_METADATA_COLUMN_KIND_TEXT: {
      rc = vec0_metadata_filter_text(p, value, buffer, size, op, b, metadata_idx, chunk_rowid, aMetadataIn, argv_idx);
      if(rc != SQLITE_OK) {
        goto done;
      }
      break;
    }
  }
  done:
    sqlite3_free(buffer);
    return rc;
}

static int vec0_zonemap_excludes(vec0_vtab *p, i64 chunk, const char *idxStr,
                                int argc, sqlite3_value **argv,
                                struct Array *metadataIn, int *excluded) {
  *excluded = 0;
  for (int i = 0; i < argc; i++) {
    int idx = 1 + i * 4;
    if (idxStr[idx] != VEC0_IDXSTR_KIND_METADATA_CONSTRAINT) continue;
    int column = idxStr[idx + 1] - 'A';
    int op = idxStr[idx + 2];
    vec0_metadata_column_kind kind = p->metadata_columns[column].kind;
    if (kind == VEC0_METADATA_COLUMN_KIND_TEXT) continue;
    Vec0ZoneMap bounds;
    int state;
    int rc = vec0_zonemap_read(p, column, chunk, &bounds, &state);
    if (rc != SQLITE_OK) return rc;
    if (state != 2) continue;
    int below, above, atMin, atMax;
    if (kind == VEC0_METADATA_COLUMN_KIND_FLOAT) {
      if (!(bounds.f[0] <= bounds.f[1])) continue;
      double target = sqlite3_value_double(argv[i]);
      below = target < bounds.f[0]; above = target > bounds.f[1];
      atMin = target == bounds.f[0]; atMax = target == bounds.f[1];
    } else {
      if (bounds.i[0] > bounds.i[1]) continue;
      if (op == VEC0_METADATA_OPERATOR_IN) {
        for (size_t j = 0; j < metadataIn->length; j++) {
          struct Vec0MetadataIn *in = &((struct Vec0MetadataIn *)metadataIn->z)[j];
          if (in->argv_idx != i) continue;
          i64 *values = in->array.z;
          size_t lo = 0, hi = in->array.length;
          while (lo < hi) {
            size_t mid = lo + (hi - lo) / 2;
            if (values[mid] < bounds.i[0]) lo = mid + 1;
            else hi = mid;
          }
          *excluded = lo == in->array.length || values[lo] > bounds.i[1];
          break;
        }
        if (*excluded) return SQLITE_OK;
        continue;
      }
      i64 target = kind == VEC0_METADATA_COLUMN_KIND_BOOLEAN
                     ? !!sqlite3_value_int(argv[i]) : sqlite3_value_int64(argv[i]);
      below = target < bounds.i[0]; above = target > bounds.i[1];
      atMin = target == bounds.i[0]; atMax = target == bounds.i[1];
    }
    switch (op) {
      case VEC0_METADATA_OPERATOR_EQ: *excluded = below || above; break;
      case VEC0_METADATA_OPERATOR_GT: *excluded = above || atMax; break;
      case VEC0_METADATA_OPERATOR_GE: *excluded = above; break;
      case VEC0_METADATA_OPERATOR_LT: *excluded = below || atMin; break;
      case VEC0_METADATA_OPERATOR_LE: *excluded = below; break;
      case VEC0_METADATA_OPERATOR_NE: *excluded = atMin && atMax; break;
      default: break;
    }
    if (*excluded) return SQLITE_OK;
  }
  return SQLITE_OK;
}

#ifdef SQLITE_VEC_TEST
static i64 g_vec0_blob_bytes_read = 0;
#endif

/* Keep each vector at its normal chunk offset so distance/ranking uses the
 * same filtered bitmap for whole-chunk and selective reads. */
static int vec0_read_vector_chunk(sqlite3_blob *blob, u8 *data, u8 *selected,
                                 int count, int stride, int offset) {
  // Many small BLOB calls can cost more than copying the whole chunk. Keep
  // dense chunks contiguous, and charge 64 KiB of saved copying per read run.
  int kept = 0, runs = 0, previous = 0;
  for (int i = 0; i < count; i++) {
    int current = bitmap_get(selected, i);
    kept += current;
    runs += current && !previous;
    if (kept > count / 8 ||
        (i64)kept * stride + (i64)runs * 65536 >= (i64)count * stride) {
#ifdef SQLITE_VEC_TEST
      g_vec0_blob_bytes_read += (i64)count * stride;
#endif
      return sqlite3_blob_read(blob, data, count * stride, offset);
    }
    previous = current;
  }
  for (int i = 0; i < count;) {
    if (!bitmap_get(selected, i)) { i++; continue; }
    int start = i++;
    while (i < count && bitmap_get(selected, i)) i++;
#ifdef SQLITE_VEC_TEST
    g_vec0_blob_bytes_read += (i64)(i - start) * stride;
#endif
    int rc = sqlite3_blob_read(blob, data + start * stride,
                               (i - start) * stride, offset + start * stride);
    if (rc != SQLITE_OK) return rc;
  }
  return SQLITE_OK;
}

// The MATCH argument is always first. Its first payload byte selects
// exact ranking independently of result projection and ORDER BY.
static int vec0_exact_plan(const char *idxStr) {
#if VEC_EXACT_FLAT
  return idxStr[2] == 'R';
#else
  (void)idxStr;
  return 0;
#endif
}

#if VEC_EXACT_FLAT
#include "sqlite-vec-exact.c"
#endif

#if SQLITE_VEC_ENABLE_WIDE_COSINE
typedef struct {
  i64 chunk, slot, rowid;
} Vec0Position;

typedef struct {
  Vec0Position *positions;
  size_t count, first, end;
  int parameter;
} Vec0Gather;

static int vec0_position_order(const void *a, const void *b) {
  const Vec0Position *x = a, *y = b;
  return (x->chunk > y->chunk) - (x->chunk < y->chunk);
}

static int vec0_gather_positions(vec0_vtab *p, const struct Array *ids,
                                 Vec0Gather *g) {
  g->positions = sqlite3_malloc64(ids->length * sizeof(Vec0Position));
  if (!g->positions) return SQLITE_NOMEM;
  for (size_t i = 0; i < ids->length; i++) {
    Vec0Position *pos = &g->positions[g->count];
    pos->rowid = ((const i64 *)ids->z)[i];
    int rc = vec0_get_chunk_position(p, pos->rowid, NULL, &pos->chunk, &pos->slot);
    if (rc == SQLITE_EMPTY) continue;
    if (rc != SQLITE_OK) return rc;
    if (pos->slot < 0 || pos->slot >= p->chunk_size) {
      vtab_set_error(&p->base, "invalid gathered slot for rowid %lld", pos->rowid);
      return SQLITE_CORRUPT;
    }
    g->count++;
  }
  qsort(g->positions, g->count, sizeof(Vec0Position), vec0_position_order);
  return SQLITE_OK;
}

// Rebind only the chunk. SQLite keeps the original partition predicates.
static int vec0_gather_next(Vec0Gather *g, sqlite3_stmt *stmt) {
  while (g->end < g->count) {
    g->first = g->end;
    i64 chunk = g->positions[g->first].chunk;
    do { g->end++; } while (g->end < g->count && g->positions[g->end].chunk == chunk);
    int rc = sqlite3_reset(stmt);
    if (rc != SQLITE_OK) return rc;
    rc = sqlite3_bind_int64(stmt, g->parameter, chunk);
    if (rc != SQLITE_OK) return rc;
    rc = sqlite3_step(stmt);
    if (rc != SQLITE_DONE) return rc;
  }
  return SQLITE_DONE;
}

static int vec0_gather_mask(vec0_vtab *p, const Vec0Gather *g, const void *rowids,
                            u8 *valid, u8 *mask) {
  for (size_t i = g->first; i < g->end; i++) {
    const Vec0Position *pos = &g->positions[i];
    i64 actual;
    memcpy(&actual, (const u8 *)rowids + pos->slot * sizeof(i64), sizeof(i64));
    if (actual != pos->rowid || !bitmap_get(valid, pos->slot)) {
      vtab_set_error(&p->base, "invalid gathered slot for rowid %lld", pos->rowid);
      return SQLITE_CORRUPT;
    }
    bitmap_set(mask, pos->slot, 1);
  }
  return SQLITE_OK;
}

static int vec0_wide_cosine_plan(const struct VectorColumnDefinition *column,
                                 const char *idxStr, int argc) {
  if (column->element_type != SQLITE_VEC_ELEMENT_TYPE_FLOAT32 ||
      column->distance_metric != VEC0_DISTANCE_METRIC_COSINE) return 0;
  // MMR diversity selection depends on the original candidate tie order.
  for (int i = 0; i < argc; i++) {
    if (idxStr[1 + 4 * i] == VEC0_IDXSTR_KIND_KNN_MMR_LAMBDA) return 0;
  }
  return 1;
}

typedef struct {
  double score;
  i64 id;
} Vec0CosineHit;

static int vec0_cosine_order(const void *left, const void *right) {
  const Vec0CosineHit *a = left, *b = right;
  if (a->score != b->score) return a->score > b->score ? -1 : 1;
  return (a->id > b->id) - (a->id < b->id);
}

// Keep the worst retained hit at the root. Do not round the key to a
// distance until after the last chunk: even 1 - score can lose low bits.
static void vec0_cosine_offer(Vec0CosineHit *heap, i64 *used, i64 k,
                              Vec0CosineHit hit) {
  if (*used < k) {
    i64 i = (*used)++;
    while (i && vec0_cosine_order(&hit, &heap[(i - 1) / 2]) > 0) {
      heap[i] = heap[(i - 1) / 2];
      i = (i - 1) / 2;
    }
    heap[i] = hit;
    return;
  }
  if (vec0_cosine_order(&hit, heap) >= 0) return;
  i64 i = 0;
  while (2 * i + 1 < k) {
    i64 child = 2 * i + 1;
    if (child + 1 < k && vec0_cosine_order(heap + child, heap + child + 1) < 0)
      child++;
    if (vec0_cosine_order(&hit, heap + child) >= 0) break;
    heap[i] = heap[child];
    i = child;
  }
  heap[i] = hit;
}

static double vec0_wide_cosine(const u8 *a, const u8 *b, size_t dims) {
  double dot = 0, aa = 0, bb = 0;
  for (size_t i = 0; i < dims; i++) {
    float x, y;
    memcpy(&x, a + i * sizeof(x), sizeof(x));
    memcpy(&y, b + i * sizeof(y), sizeof(y));
    dot += (double)x * y;
    aa += (double)x * x;
    bb += (double)y * y;
  }
  if (aa == 0 || bb == 0) return NAN;
  return dot / (sqrt(aa) * sqrt(bb));
}

// Align each window to a bitmap byte so selection bits need no shifting.
static int vec0_cosine_window_slots(int chunk_size, int stride) {
  int slots = (256 * 1024 / stride / CHAR_BIT) * CHAR_BIT;
  return slots > 0 && slots < chunk_size ? slots : chunk_size;
}

static void vec0_cosine_scan(Vec0CosineHit *heap, i64 *used, i64 k,
                             int slots, u8 *valid, const void *ids,
                             const u8 *vectors, const u8 *query, size_t dims,
                             const char *plan, int argc, sqlite3_value **argv) {
  for (int i = 0; i < slots; i++) {
    if (!bitmap_get(valid, i)) continue;
    double score = vec0_wide_cosine(vectors + i * dims * sizeof(f32), query, dims);
    if (plan && !vec0_distance_constraints_satisfied((f32)(1.0 - score), plan,
                                                     argc, argv)) continue;
    Vec0CosineHit hit;
    memcpy(&hit.id, (const u8 *)ids + i * sizeof(hit.id), sizeof(hit.id));
    hit.score = isfinite(score) ? score : -INFINITY;
    vec0_cosine_offer(heap, used, k, hit);
  }
}
#endif

int vec0Filter_knn_chunks_iter(vec0_vtab *p, sqlite3_stmt *stmtChunks,
                               struct VectorColumnDefinition *vector_column,
                               int vectorColumnIdx, struct Array *arrayRowidsIn,
                               struct Array * aMetadataIn,
                               const char * idxStr, int argc, sqlite3_value ** argv,
                               void *queryVector, i64 k, i64 **out_topk_rowids,
                               f32 **out_topk_distances, i64 *out_used) {
#if VEC_EXACT_FLAT
  ExactHit *strict_heap = NULL;
#endif
  // for each chunk, get top min(k, chunk_size) rowid + distances to query vec.
  // then reconcile all topk_chunks for a true top k.
  // output only rowids + distances for now

  int rc = SQLITE_OK;
  sqlite3_blob *blobVectors = NULL;
  sqlite3_blob *metadataBlobs[VEC0_MAX_METADATA_COLUMNS] = {0};
#if SQLITE_VEC_ENABLE_WIDE_COSINE
  Vec0CosineHit *cosine = NULL;
  Vec0Gather gather = {0};
  if (k > 0 && vec0_wide_cosine_plan(vector_column, idxStr, argc)) {
    cosine = sqlite3_malloc64(k * sizeof(*cosine));
    if (!cosine) return SQLITE_NOMEM;
  }
#endif

  void *baseVectors = NULL; // One window for wide cosine, one chunk otherwise.

  // OWNED BY CALLER ON SUCCESS
  i64 *topk_rowids = NULL; // memory: k * 4
  // OWNED BY CALLER ON SUCCESS
  f32 *topk_distances = NULL; // memory: k * 4

  i64 *tmp_topk_rowids = NULL;    // memory: k * 4
  f32 *tmp_topk_distances = NULL; // memory: k * 4
  f32 *chunk_distances = NULL;    // memory: chunk_size * 4
  u8 *b = NULL;                   // memory: chunk_size / 8
  i32 *chunk_topk_idxs = NULL;    // memory: k * 4
  u8 *bmRowids = NULL;            // memory: chunk_size / 8
  u8 *bmMetadata = NULL;          // memory: chunk_size / 8

  // Output storage is shared by the heap and chunk-sort paths.

  topk_rowids = sqlite3_malloc(k * sizeof(i64));
  if (!topk_rowids) {
    rc = SQLITE_NOMEM;
    goto cleanup;
  }
  memset(topk_rowids, 0, k * sizeof(i64));

  topk_distances = sqlite3_malloc(k * sizeof(f32));
  if (!topk_distances) {
    rc = SQLITE_NOMEM;
    goto cleanup;
  }
  memset(topk_distances, 0, k * sizeof(f32));

  int use_chunk_sort = !vec0_exact_plan(idxStr);
#if SQLITE_VEC_ENABLE_WIDE_COSINE
  if (cosine) use_chunk_sort = 0;
#endif
  if (use_chunk_sort) {
    tmp_topk_rowids = sqlite3_malloc(k * sizeof(i64));
    if (!tmp_topk_rowids) {
      rc = SQLITE_NOMEM;
      goto cleanup;
    }
    memset(tmp_topk_rowids, 0, k * sizeof(i64));

    tmp_topk_distances = sqlite3_malloc(k * sizeof(f32));
    if (!tmp_topk_distances) {
      rc = SQLITE_NOMEM;
      goto cleanup;
    }
    memset(tmp_topk_distances, 0, k * sizeof(f32));

    chunk_distances = sqlite3_malloc(p->chunk_size * sizeof(f32));
    if (!chunk_distances) {
      rc = SQLITE_NOMEM;
      goto cleanup;
    }

    chunk_topk_idxs = sqlite3_malloc(k * sizeof(i32));
    if (!chunk_topk_idxs) {
      rc = SQLITE_NOMEM;
      goto cleanup;
    }
  }

  i64 k_used = 0;
  const int stride = vector_column_byte_size(*vector_column);
  int buffer_slots = p->chunk_size;
#if SQLITE_VEC_ENABLE_WIDE_COSINE
  if (cosine) buffer_slots = vec0_cosine_window_slots(p->chunk_size, stride);
#endif
  i64 baseVectorsSize = (i64)buffer_slots * stride;
  baseVectors = sqlite3_malloc(baseVectorsSize);
  if (!baseVectors) {
    rc = SQLITE_NOMEM;
    goto cleanup;
  }

  b = bitmap_new(p->chunk_size);
  if (!b) {
    rc = SQLITE_NOMEM;
    goto cleanup;
  }

#if SQLITE_VEC_ENABLE_WIDE_COSINE
  gather.parameter = sqlite3_bind_parameter_index(stmtChunks, ":gather_chunk");
  if (gather.parameter) {
    rc = vec0_gather_positions(p, arrayRowidsIn, &gather);
    if (rc != SQLITE_OK) goto cleanup;
    arrayRowidsIn = NULL; // The checked slot mask replaces per-row searches.
  }
#endif
  bmRowids = arrayRowidsIn ? bitmap_new(p->chunk_size) : NULL;
  if (arrayRowidsIn && !bmRowids) {
    rc = SQLITE_NOMEM;
    goto cleanup;
  }

  bmMetadata = bitmap_new(p->chunk_size);
  if(!bmMetadata) {
    rc = SQLITE_NOMEM;
    goto cleanup;
  }

  int idxStrLength = strlen(idxStr);
  int numValueEntries = (idxStrLength-1) / 4;
  assert(numValueEntries == argc);
  int hasMetadataFilters = 0;
  int hasDistanceConstraints = 0;
  for(int i = 0; i < argc; i++) {
    int idx = 1 + (i * 4);
    char kind = idxStr[idx + 0];
    if(kind == VEC0_IDXSTR_KIND_METADATA_CONSTRAINT) {
      hasMetadataFilters = 1;
    }
    else if(kind == VEC0_IDXSTR_KIND_KNN_DISTANCE_CONSTRAINT) {
      hasDistanceConstraints = 1;
    }
  }

#if VEC_EXACT_FLAT
  if (vec0_exact_plan(idxStr)) {
    strict_heap = sqlite3_malloc64(k * sizeof(*strict_heap));
    if (!strict_heap) {
      rc = SQLITE_NOMEM;
      goto cleanup;
    }
  }
#endif
  while (true) {
#if SQLITE_VEC_ENABLE_WIDE_COSINE
    if (gather.parameter) rc = vec0_gather_next(&gather, stmtChunks);
    else
#endif
      rc = sqlite3_step(stmtChunks);
    if (rc == SQLITE_DONE) {
      break;
    }
    if (rc != SQLITE_ROW) {
      vtab_set_error(&p->base, "chunks iter error");
      rc = SQLITE_ERROR;
      goto cleanup;
    }
    if (chunk_distances) {
      memset(chunk_distances, 0, p->chunk_size * sizeof(f32));
      memset(chunk_topk_idxs, 0, k * sizeof(i32));
    }
    bitmap_clear(b, p->chunk_size);

    i64 chunk_id = sqlite3_column_int64(stmtChunks, 0);
    unsigned char *chunkValidity =
        (unsigned char *)sqlite3_column_blob(stmtChunks, 1);
    i64 validitySize = sqlite3_column_bytes(stmtChunks, 1);
    if (validitySize != p->chunk_size / CHAR_BIT) {
      // IMP: V05271_22109
      vtab_set_error(
          &p->base,
          "chunk validity size doesn't match - expected %lld, found %lld",
          p->chunk_size / CHAR_BIT, validitySize);
      rc = SQLITE_ERROR;
      goto cleanup;
    }

    i64 *chunkRowids = (i64 *)sqlite3_column_blob(stmtChunks, 2);
    i64 rowidsSize = sqlite3_column_bytes(stmtChunks, 2);
    if (rowidsSize != p->chunk_size * sizeof(i64)) {
      // IMP: V02796_19635
      vtab_set_error(&p->base, "rowids size doesn't match");
      vtab_set_error(
          &p->base,
          "chunk rowids size doesn't match - expected %lld, found %lld",
          p->chunk_size * sizeof(i64), rowidsSize);
      rc = SQLITE_ERROR;
      goto cleanup;
    }

#if SQLITE_VEC_ENABLE_WIDE_COSINE
    if (gather.parameter) {
      rc = vec0_gather_mask(p, &gather, chunkRowids, chunkValidity, b);
      if (rc != SQLITE_OK) goto cleanup;
    } else
#endif
      bitmap_copy(b, chunkValidity, p->chunk_size);
    if (arrayRowidsIn) {
      bitmap_clear(bmRowids, p->chunk_size);

      for (int i = 0; i < p->chunk_size; i++) {
        if (!bitmap_get(chunkValidity, i)) {
          continue;
        }
        // SQLite column BLOBs need not be aligned for int64_t loads.
        i64 id;
        memcpy(&id, (const u8 *)chunkRowids + i * sizeof(id), sizeof(id));
        bitmap_set(bmRowids, i, vec0_rowids_contains(arrayRowidsIn, id));
      }
      bitmap_and_inplace(b, bmRowids, p->chunk_size);
    }

    if (hasMetadataFilters && p->zoneMaps) {
      int excluded;
      rc = vec0_zonemap_excludes(p, chunk_id, idxStr, argc, argv, aMetadataIn, &excluded);
      if (rc != SQLITE_OK) goto cleanup;
      if (excluded) continue;
    }
    if(hasMetadataFilters) {
      for(int i = 0; i < argc; i++) {
        int idx = 1 + (i * 4);
        char kind = idxStr[idx + 0];
        if(kind != VEC0_IDXSTR_KIND_METADATA_CONSTRAINT) {
          continue;
        }
        int metadata_idx = idxStr[idx + 1] - 'A';
        int operator = idxStr[idx + 2];

        if(!metadataBlobs[metadata_idx]) {
          rc = sqlite3_blob_open(p->db, p->schemaName, p->shadowMetadataChunksNames[metadata_idx], "data", chunk_id, 0, &metadataBlobs[metadata_idx]);
          vtab_set_error(&p->base, "Could not open metadata blob");
          if(rc != SQLITE_OK) {
            goto cleanup;
          }
        }

        bitmap_clear(bmMetadata, p->chunk_size);
        rc = vec0_set_metadata_filter_bitmap(p, metadata_idx, operator, argv[i], metadataBlobs[metadata_idx], chunk_id, bmMetadata, p->chunk_size, aMetadataIn, i);
        if(rc != SQLITE_OK) {
          vtab_set_error(&p->base, "Could not filter metadata fields");
          if(rc != SQLITE_OK) {
            goto cleanup;
          }
        }
        bitmap_and_inplace(b, bmMetadata, p->chunk_size);
      }
    }

    // A chunk whose rowid and metadata filters keep no row offers no
    // candidate, so its vectors are never read.
    if (!bitmap_any(b, p->chunk_size)) {
      continue;
    }

    // open the vector chunk blob for the current chunk
    rc = sqlite3_blob_open(p->db, p->schemaName,
                           p->shadowVectorChunksNames[vectorColumnIdx],
                           "vectors", chunk_id, 0, &blobVectors);
    if (rc != SQLITE_OK) {
      vtab_set_error(&p->base, "could not open vectors blob for chunk %lld",
                     chunk_id);
      rc = SQLITE_ERROR;
      goto cleanup;
    }

    i64 currentBaseVectorsSize = sqlite3_blob_bytes(blobVectors);
    i64 expectedBaseVectorsSize =
        p->chunk_size * vector_column_byte_size(*vector_column);
    if (currentBaseVectorsSize != expectedBaseVectorsSize) {
      // IMP: V16465_00535
      vtab_set_error(
          &p->base,
          "vectors blob size doesn't match - expected %lld, found %lld",
          expectedBaseVectorsSize, currentBaseVectorsSize);
      rc = SQLITE_ERROR;
      goto cleanup;
    }
    for (int start = 0; start < p->chunk_size; start += buffer_slots) {
      int count = p->chunk_size - start;
      if (count > buffer_slots) count = buffer_slots;
      u8 *selected = b + start / CHAR_BIT;
      if (buffer_slots < p->chunk_size && !bitmap_any(selected, count)) continue;
      rc = vec0_read_vector_chunk(blobVectors, baseVectors, selected, count,
                                  stride, start * stride);
      if (rc != SQLITE_OK) break;
#if SQLITE_VEC_ENABLE_WIDE_COSINE
      if (cosine) {
        vec0_cosine_scan(cosine, &k_used, k, count, selected,
                         (const u8 *)chunkRowids + start * sizeof(i64),
                         baseVectors, queryVector, vector_column->dimensions,
                         hasDistanceConstraints ? idxStr : NULL, argc, argv);
      }
#endif
    }

    if (rc != SQLITE_OK) {
      vtab_set_error(&p->base, "vectors blob read error for %lld", chunk_id);
      rc = SQLITE_ERROR;
      goto cleanup;
    }

#if VEC_EXACT_FLAT
    if (strict_heap) {
      rc = exact_scan(strict_heap, &k_used, k, p->chunk_size, b, chunkRowids,
                      baseVectors, queryVector, vector_column->dimensions);
      if (rc != SQLITE_OK) {
        vtab_set_error(&p->base, "Invalid stored vector for exact L2");
        goto cleanup;
      }
      sqlite3_blob_close(blobVectors);
      blobVectors = NULL;
      continue;
    }
#endif
#if SQLITE_VEC_ENABLE_WIDE_COSINE
    if (cosine) {
      sqlite3_blob_close(blobVectors);
      blobVectors = NULL;
      continue;
    }
#endif
    int use_l2_cutoff =
        (vector_column->element_type == SQLITE_VEC_ELEMENT_TYPE_FLOAT32 &&
         vector_column->distance_metric == VEC0_DISTANCE_METRIC_L2 &&
         vector_column->dimensions > 64 &&
         k_used == k &&
         isfinite(topk_distances[k - 1]));
    f32 cutoff_sqr = FLT_MAX;
    if (use_l2_cutoff) {
      double c_hi = (double)topk_distances[k - 1] * (1.0 + 1e-5) + 1e-12;
      double c_sq = c_hi * c_hi;
      if (isfinite(c_sq) && c_sq < (double)FLT_MAX) {
        cutoff_sqr = (f32)c_sq;
      } else {
        use_l2_cutoff = 0;
      }
    }

    for (int i = 0; i < p->chunk_size; i++) {
      if (!bitmap_get(b, i)) {
        continue;
      };

      size_t stride = vector_column_byte_size(*vector_column);
      f32 result;
      if (use_l2_cutoff) {
        int skipped = 0;
#ifdef SQLITE_VEC_ENABLE_NEON
        result = l2_sqr_float_neon_cutoff((const u8 *)baseVectors + i * stride,
                                          queryVector, vector_column->dimensions,
                                          cutoff_sqr, &skipped);
#else
        result = vec0_distance_full((const u8 *)baseVectors + i * stride,
                                    queryVector, vector_column->dimensions,
                                    vector_column->element_type,
                                    vector_column->distance_metric);
#endif
        if (skipped) {
          bitmap_set(b, i, 0);
          continue;
        }
      } else {
        result = vec0_distance_full((const u8 *)baseVectors + i * stride,
                                    queryVector, vector_column->dimensions,
                                    vector_column->element_type,
                                    vector_column->distance_metric);
      }

      chunk_distances[i] = result;
    }

    if(hasDistanceConstraints) {
      for(int i = 0; i < p->chunk_size; i++) {
        if(bitmap_get(b, i) &&
           !vec0_distance_constraints_satisfied(chunk_distances[i], idxStr,
                                                argc, argv)) {
          bitmap_set(b, i, 0);
        }
      }
    }

    int used1;
    min_idx(chunk_distances, p->chunk_size, b, chunk_topk_idxs,
            min(k, p->chunk_size), &used1);

    i64 used;
    merge_sorted_lists(topk_distances, topk_rowids, k_used, chunk_distances,
                       chunkRowids, chunk_topk_idxs,
                       min(min(k, p->chunk_size), used1), tmp_topk_distances,
                       tmp_topk_rowids, k, &used);

    for (int i = 0; i < used; i++) {
      topk_rowids[i] = tmp_topk_rowids[i];
      topk_distances[i] = tmp_topk_distances[i];
    }
    k_used = used;
    // blobVectors is always opened with read-only permissions, so this never
    // fails.
    sqlite3_blob_close(blobVectors);
    blobVectors = NULL;
  }

#if VEC_EXACT_FLAT
  if (strict_heap) {
    rc = exact_finish(strict_heap, k_used, topk_rowids, topk_distances);
    if (rc != SQLITE_OK) {
      vtab_set_error(&p->base, "Exact L2 distance exceeds the float32 range");
      goto cleanup;
    }
  }
#endif
#if SQLITE_VEC_ENABLE_WIDE_COSINE
  if (cosine) {
    qsort(cosine, k_used, sizeof(*cosine), vec0_cosine_order);
    for (i64 i = 0; i < k_used; i++) {
      topk_rowids[i] = cosine[i].id;
      topk_distances[i] = isfinite(cosine[i].score)
                            ? (f32)(1.0 - cosine[i].score) : NAN;
    }
  }
#endif
  *out_topk_rowids = topk_rowids;
  *out_topk_distances = topk_distances;
  *out_used = k_used;
  rc = SQLITE_OK;

cleanup:
#if SQLITE_VEC_ENABLE_WIDE_COSINE
  sqlite3_free(cosine);
  sqlite3_free(gather.positions);
#endif
#if VEC_EXACT_FLAT
  sqlite3_free(strict_heap);
#endif
  if (rc != SQLITE_OK) {
    sqlite3_free(topk_rowids);
    sqlite3_free(topk_distances);
  }
  sqlite3_free(chunk_topk_idxs);
  sqlite3_free(tmp_topk_rowids);
  sqlite3_free(tmp_topk_distances);
  sqlite3_free(b);
  sqlite3_free(bmRowids);
  sqlite3_free(baseVectors);
  sqlite3_free(chunk_distances);
  sqlite3_free(bmMetadata);
  for(int i = 0; i < VEC0_MAX_METADATA_COLUMNS; i++) {
    sqlite3_blob_close(metadataBlobs[i]);
  }
  // blobVectors is always opened with read-only permissions, so this never
  // fails.
  sqlite3_blob_close(blobVectors);
  return rc;
}

#if SQLITE_VEC_ENABLE_RESCORE
#include "sqlite-vec-rescore.c"
#endif

#if SQLITE_VEC_ENABLE_DISKANN
#if COMPILER_SUPPORTS_VTAB_IN
/**
 * Rank the rows a `rowid in (...)` constraint names by their exact distances
 * to the query, keeping the k nearest in ascending order of distance. A rowid
 * or id the table does not have is skipped. The vectors are read from
 * _vectorsNN, which holds the buffered rows as well as the graph's.
 */
static int diskann_knn_rowids_in(vec0_vtab *p, int vec_col_idx,
                                 const struct Array *rowidsIn,
                                 const void *queryVector, size_t dimensions,
                                 enum VectorElementType elementType, i64 k,
                                 i64 *outRowids, f32 *outDistances,
                                 int *outCount) {
  struct VectorColumnDefinition *col = &p->vector_columns[vec_col_idx];
  int vectorSize = (int)vector_column_byte_size(*col);
  sqlite3_stmt *stmt = NULL;
  int count = 0;
  int rc = SQLITE_DONE;
  char *zSql = sqlite3_mprintf(
      "SELECT vector FROM " VEC0_SHADOW_VECTORS_N_NAME " WHERE rowid = ?",
      p->schemaName, p->tableName, vec_col_idx);
  if (!zSql) return SQLITE_NOMEM;
  rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, NULL);
  sqlite3_free(zSql);
  if (rc != SQLITE_OK) return rc;

  for (size_t n = 0; n < rowidsIn->length; n++) {
    i64 rowid = ((const i64 *)rowidsIn->z)[n];
    sqlite3_reset(stmt);
    sqlite3_bind_int64(stmt, 1, rowid);
    rc = sqlite3_step(stmt);
    if (rc == SQLITE_DONE) continue;
    if (rc != SQLITE_ROW) break;
    rc = SQLITE_DONE;
    if (sqlite3_column_bytes(stmt, 0) != vectorSize) {
      rc = SQLITE_CORRUPT;
      break;
    }
    f32 distance = vec0_distance_full(queryVector, sqlite3_column_blob(stmt, 0),
                                      dimensions, elementType,
                                      col->distance_metric);

    if (count == k && distance >= outDistances[count - 1]) continue;
    int i = count < k ? count++ : count - 1;
    while (i > 0 && outDistances[i - 1] > distance) {
      outRowids[i] = outRowids[i - 1];
      outDistances[i] = outDistances[i - 1];
      i--;
    }
    outRowids[i] = rowid;
    outDistances[i] = distance;
  }
  sqlite3_finalize(stmt);
  if (rc != SQLITE_DONE) return rc;
  *outCount = count;
  return SQLITE_OK;
}
#endif

/**
 * Handle a KNN query using the DiskANN graph search.
 */
static int vec0Filter_knn_diskann(
    vec0_cursor *pCur, vec0_vtab *p, int idxNum,
    const char *idxStr, int argc, sqlite3_value **argv) {

  int rc;
  int vectorColumnIdx = idxNum;
  struct VectorColumnDefinition *vector_column = &p->vector_columns[vectorColumnIdx];
  struct vec0_query_knn_data *knn_data;

  knn_data = sqlite3_malloc(sizeof(*knn_data));
  if (!knn_data) return SQLITE_NOMEM;
  memset(knn_data, 0, sizeof(*knn_data));

  // Parse query_idx, k_idx and rowid_in_idx from idxStr
  int query_idx = -1;
  int k_idx = -1;
  int offset_idx = -1;
  int rowid_in_idx = -1;
  for (int i = 0; i < argc; i++) {
    if (idxStr[1 + (i * 4)] == VEC0_IDXSTR_KIND_KNN_MATCH) {
      query_idx = i;
    }
    if (idxStr[1 + (i * 4)] == VEC0_IDXSTR_KIND_KNN_K) {
      k_idx = i;
    }
    if (idxStr[1 + (i * 4)] == VEC0_IDXSTR_KIND_KNN_OFFSET) {
      offset_idx = i;
    }
    if (idxStr[1 + (i * 4)] == VEC0_IDXSTR_KIND_KNN_ROWID_IN) {
      rowid_in_idx = i;
    }
  }
  assert(query_idx >= 0);
  assert(k_idx >= 0);

  // Extract query vector
  void *queryVector;
  size_t dimensions;
  enum VectorElementType elementType;
  vector_cleanup queryVectorCleanup = vector_cleanup_noop;
  char *pzError;

  rc = vector_from_value(argv[query_idx], &queryVector, &dimensions,
                          &elementType, &queryVectorCleanup, &pzError);
  if (rc != SQLITE_OK) {
    vtab_set_error(&p->base, "Invalid query vector: %z", pzError);
    sqlite3_free(knn_data);
    return SQLITE_ERROR;
  }

  if (elementType != vector_column->element_type ||
      dimensions != vector_column->dimensions) {
    vtab_set_error(&p->base, "Query vector type/dimension mismatch");
    queryVectorCleanup(queryVector);
    sqlite3_free(knn_data);
    return SQLITE_ERROR;
  }

  i64 k = sqlite3_value_int64(argv[k_idx]);
  if (k <= 0) {
    knn_data->k = 0;
    knn_data->k_used = 0;
    pCur->knn_data = knn_data;
    pCur->query_plan = VEC0_QUERY_PLAN_KNN;
    queryVectorCleanup(queryVector);
    return SQLITE_OK;
  }
  if (offset_idx >= 0) {
    i64 knn_offset = sqlite3_value_int64(argv[offset_idx]);
    if (knn_offset > 0) {
      k += knn_offset;
    }
  }

  // Run DiskANN search
  i64 *resultRowids = sqlite3_malloc(k * sizeof(i64));
  f32 *resultDistances = sqlite3_malloc(k * sizeof(f32));
  if (!resultRowids || !resultDistances) {
    sqlite3_free(resultRowids);
    sqlite3_free(resultDistances);
    queryVectorCleanup(queryVector);
    sqlite3_free(knn_data);
    return SQLITE_NOMEM;
  }

  int resultCount = 0;
  struct Array *rowidsIn = NULL;
  rc = SQLITE_OK;
#if COMPILER_SUPPORTS_VTAB_IN
  if (rowid_in_idx >= 0) {
    rc = vec0_rowids_in_collect(p, argv[rowid_in_idx], 0, 0, &rowidsIn);
  }
#endif
  // A small rowid filter names its candidates, so each is ranked by its
  // exact distance from _vectorsNN, which holds the buffered rows too. A
  // larger one is applied during the graph search and the buffer scan.
#if COMPILER_SUPPORTS_VTAB_IN
  if (rc == SQLITE_OK && vec0_rowids_rank_exact(rowidsIn)) {
    rc = diskann_knn_rowids_in(p, vectorColumnIdx, rowidsIn,
                               queryVector, dimensions, elementType, k,
                               resultRowids, resultDistances, &resultCount);
  } else
#endif
  if (rc == SQLITE_OK) {
    rc = diskann_search(p, vectorColumnIdx, queryVector, dimensions,
                        elementType, (int)k, 0, rowidsIn,
                        resultRowids, resultDistances, &resultCount);
  }

  if (rc != SQLITE_OK) {
    if (rowidsIn) array_cleanup(rowidsIn);
    sqlite3_free(rowidsIn);
    queryVectorCleanup(queryVector);
    sqlite3_free(resultRowids);
    sqlite3_free(resultDistances);
    sqlite3_free(knn_data);
    return rc;
  }

  // Scan _diskann_buffer for any buffered (unflushed) vectors and merge
  // with graph results. This ensures no recall loss for buffered vectors.
  // A small rowid filter has already ranked the buffered rows it names.
  if (!vec0_rowids_rank_exact(rowidsIn)) {
    sqlite3_stmt *bufStmt = NULL;
    char *zSql = sqlite3_mprintf(
        "SELECT rowid, vector FROM " VEC0_SHADOW_DISKANN_BUFFER_N_NAME,
        p->schemaName, p->tableName, vectorColumnIdx);
    if (!zSql) {
      if (rowidsIn) array_cleanup(rowidsIn);
      sqlite3_free(rowidsIn);
      queryVectorCleanup(queryVector);
      sqlite3_free(resultRowids);
      sqlite3_free(resultDistances);
      sqlite3_free(knn_data);
      return SQLITE_NOMEM;
    }
    int bufRc = sqlite3_prepare_v2(p->db, zSql, -1, &bufStmt, NULL);
    sqlite3_free(zSql);
    if (bufRc == SQLITE_OK) {
      while (sqlite3_step(bufStmt) == SQLITE_ROW) {
        i64 bufRowid = sqlite3_column_int64(bufStmt, 0);
        if (!vec0_rowids_contains(rowidsIn, bufRowid)) continue;
        const void *bufVec = sqlite3_column_blob(bufStmt, 1);
        f32 dist = vec0_distance_full(
            queryVector, bufVec, dimensions, elementType,
            vector_column->distance_metric);

        // Check if this buffer vector should replace the worst graph result
        if (resultCount < (int)k) {
          // Still have room, just add it
          resultRowids[resultCount] = bufRowid;
          resultDistances[resultCount] = dist;
          resultCount++;
        } else {
          // Find worst (largest distance) in results
          int worstIdx = 0;
          for (int wi = 1; wi < resultCount; wi++) {
            if (resultDistances[wi] > resultDistances[worstIdx]) {
              worstIdx = wi;
            }
          }
          if (dist < resultDistances[worstIdx]) {
            resultRowids[worstIdx] = bufRowid;
            resultDistances[worstIdx] = dist;
          }
        }
      }
      sqlite3_finalize(bufStmt);
    }
  }

  if (rowidsIn) array_cleanup(rowidsIn);
  sqlite3_free(rowidsIn);
  queryVectorCleanup(queryVector);

  // Sort results by distance (ascending)
  for (int si = 0; si < resultCount - 1; si++) {
    for (int sj = si + 1; sj < resultCount; sj++) {
      if (resultDistances[sj] < resultDistances[si]) {
        f32 tmpD = resultDistances[si];
        resultDistances[si] = resultDistances[sj];
        resultDistances[sj] = tmpD;
        i64 tmpR = resultRowids[si];
        resultRowids[si] = resultRowids[sj];
        resultRowids[sj] = tmpR;
      }
    }
  }

  // Apply any `distance` constraints from the WHERE clause. vec0BestIndex()
  // omits these from the query plan, so SQLite will not re-check them.
  {
    int kept = 0;
    for (int si = 0; si < resultCount; si++) {
      if (!vec0_distance_constraints_satisfied(resultDistances[si], idxStr,
                                               argc, argv)) {
        continue;
      }
      resultRowids[kept] = resultRowids[si];
      resultDistances[kept] = resultDistances[si];
      kept++;
    }
    resultCount = kept;
  }

  knn_data->k = resultCount;
  knn_data->k_used = resultCount;
  knn_data->rowids = resultRowids;
  knn_data->distances = resultDistances;
  knn_data->current_idx = 0;

  pCur->knn_data = knn_data;
  pCur->query_plan = VEC0_QUERY_PLAN_KNN;

  return SQLITE_OK;
}
#endif /* SQLITE_VEC_ENABLE_DISKANN */


/**
 * MMR greedy reranking of KNN results.
 *
 * Loads vectors for top-k candidates, then iteratively selects the
 * candidate with the best MMR score:
 *   MMR(d) = lambda * relevance(d) - (1-lambda) * max_sim(d, S)
 *
 * where relevance = 1 - normalized_distance, and max_sim is the maximum
 * cosine similarity between d and any already-selected result.
 *
 * Reorders topk_rowids and topk_distances in place.
 * After return, the first *out_n_selected entries are the MMR-selected results.
 * out_n_selected may be less than k_target if the greedy selection exhausts
 * candidates early.
 */
static int vec0_mmr_rerank(
    vec0_vtab *p,
    int vectorColumnIdx,
    struct VectorColumnDefinition *vector_column,
    i64 *topk_rowids,
    f32 *topk_distances,
    i64 k_used,
    i64 k_target,
    f32 mmr_lambda,
    i64 *out_n_selected
) {
    int rc = SQLITE_OK;

    // 1. Allocate vector storage for all candidates
    void **vectors = sqlite3_malloc64(k_used * sizeof(void *));
    if (!vectors) return SQLITE_NOMEM;
    memset(vectors, 0, k_used * sizeof(void *));

    f32 *relevance = NULL;
    i64 *out_rowids = NULL;
    f32 *out_distances = NULL;
    f32 *max_sim = NULL;
    u8 *selected = NULL;

    // 2. Load vectors from shadow tables
    for (i64 i = 0; i < k_used; i++) {
        rc = vec0_get_vector_data(p, topk_rowids[i], vectorColumnIdx,
                                  &vectors[i], NULL);
        if (rc != SQLITE_OK) goto cleanup;
    }

    // 3. Normalize distances to [0, 1] for relevance scoring
    f32 max_dist = 0.0f;
    for (i64 i = 0; i < k_used; i++) {
        if (topk_distances[i] > max_dist) max_dist = topk_distances[i];
    }
    if (max_dist < 1e-9f) max_dist = 1.0f;

    relevance = sqlite3_malloc64(k_used * sizeof(f32));
    if (!relevance) { rc = SQLITE_NOMEM; goto cleanup; }
    for (i64 i = 0; i < k_used; i++) {
        relevance[i] = 1.0f - (topk_distances[i] / max_dist);
    }

    // 4. Greedy MMR selection. max_sim[i] is candidate i's highest similarity
    // to the results selected so far, raised against each new selection
    // alone, so a step measures each remaining candidate once.
    out_rowids = sqlite3_malloc64(k_target * sizeof(i64));
    out_distances = sqlite3_malloc64(k_target * sizeof(f32));
    max_sim = sqlite3_malloc64(k_used * sizeof(f32));
    selected = sqlite3_malloc64(k_used);
    if (!out_rowids || !out_distances || !max_sim || !selected) {
        rc = SQLITE_NOMEM; goto cleanup;
    }
    memset(selected, 0, k_used);
    for (i64 i = 0; i < k_used; i++) {
        max_sim[i] = 0.0f;
    }

    i64 n_selected = 0;
    for (i64 step = 0; step < k_target && step < k_used; step++) {
        f32 best_mmr = -FLT_MAX;
        i64 best_idx = -1;

        for (i64 i = 0; i < k_used; i++) {
            if (selected[i]) continue;

            f32 mmr_score = mmr_lambda * relevance[i]
                          - (1.0f - mmr_lambda) * max_sim[i];
            if (mmr_score > best_mmr) {
                best_mmr = mmr_score;
                best_idx = i;
            }
        }

        if (best_idx < 0) break;
        selected[best_idx] = 1;
        out_rowids[step] = topk_rowids[best_idx];
        out_distances[step] = topk_distances[best_idx];
        n_selected++;

        for (i64 i = 0; i < k_used; i++) {
            if (selected[i]) continue;
            f32 d = vec0_compute_distance(vector_column,
                                          vectors[i], vectors[best_idx]);
            f32 sim = 1.0f - (d / max_dist);
            if (sim > max_sim[i]) max_sim[i] = sim;
        }
    }

    // 5. Copy only the actually-selected entries back to input arrays
    for (i64 i = 0; i < n_selected; i++) {
        topk_rowids[i] = out_rowids[i];
        topk_distances[i] = out_distances[i];
    }
    *out_n_selected = n_selected;

cleanup:
    if (vectors) {
        for (i64 i = 0; i < k_used; i++) {
            sqlite3_free(vectors[i]);
        }
        sqlite3_free(vectors);
    }
    sqlite3_free(relevance);
    sqlite3_free(out_rowids);
    sqlite3_free(out_distances);
    sqlite3_free(max_sim);
    sqlite3_free(selected);
    return rc;
}

/**
 * Flat KNN over vectors held by a storage provider: stream the column with
 * xScan and keep the k nearest that pass the rowid filter and the query's
 * distance constraints (so k counts only rows that qualify).
 */
struct vec0_knn_scan {
  struct VectorColumnDefinition *col;
  const void *query;
  vec0_distance_fn dist;
  const struct Array *rowidsIn;
  const char *idxStr;
  int argc;
  sqlite3_value **argv;
  i64 k, n;
  i64 *rowids;
  f32 *distances;
};

static int vec0_knn_scan_row(void *pArg, sqlite3_int64 rowid, const void *data, int nData) {
  struct vec0_knn_scan *s = pArg;
  if (!data || nData != (int)vector_column_byte_size(*s->col)) return SQLITE_OK;
  if (!vec0_rowids_contains(s->rowidsIn, rowid)) return SQLITE_OK;
  f32 d = s->dist(s->query, data, &s->col->dimensions);
  if (!vec0_distance_constraints_satisfied(d, s->idxStr, s->argc, s->argv)) return SQLITE_OK;
  if (s->n == s->k && d >= s->distances[s->n - 1]) return SQLITE_OK;
  i64 i = s->n < s->k ? s->n++ : s->n - 1;
  while (i > 0 && s->distances[i - 1] > d) {
    s->rowids[i] = s->rowids[i - 1];
    s->distances[i] = s->distances[i - 1];
    i--;
  }
  s->rowids[i] = rowid;
  s->distances[i] = d;
  return SQLITE_OK;
}

static int vec0_knn_storage(vec0_vtab *p, int col, const void *query,
                            const struct Array *rowidsIn, i64 k, const char *idxStr,
                            int argc, sqlite3_value **argv,
                            struct vec0_query_knn_data *knn) {
  struct vec0_knn_scan s;
  memset(&s, 0, sizeof(s));
  s.col = &p->vector_columns[col];
  s.query = query;
  s.dist = vec0_distance_resolve(s.col->element_type, s.col->distance_metric);
  s.rowidsIn = rowidsIn;
  s.idxStr = idxStr;
  s.argc = argc;
  s.argv = argv;
  s.k = k;
  s.rowids = sqlite3_malloc64(k * sizeof(i64));
  s.distances = sqlite3_malloc64(k * sizeof(f32));
  if (!s.rowids || !s.distances) {
    sqlite3_free(s.rowids);
    sqlite3_free(s.distances);
    return SQLITE_NOMEM;
  }
  if (p->storage->iVersion >= 3 && p->storage->xSearch &&
      !vec0_has_lower_bound_distance_constraint(idxStr, argc)) {
    int nOut = 0;
    const i64 *aAllow = rowidsIn ? (const i64 *)rowidsIn->z : NULL;
    int nAllow = rowidsIn ? (int)rowidsIn->length : -1;
    int sRc = p->storage->xSearch(
        p->storageHandle, col, query, (int)vector_column_byte_size(*s.col),
        (int)s.col->distance_metric, k, aAllow, nAllow, s.rowids, s.distances, &nOut);
    if (sRc == SQLITE_OK) {
      if (nOut < 0 || nOut > k) {
        sqlite3_free(s.rowids);
        sqlite3_free(s.distances);
        vtab_set_error(&p->base, "storage xSearch returned out-of-range result count");
        return SQLITE_ERROR;
      }
      memset(knn, 0, sizeof(*knn));
      knn->rowids = s.rowids;
      knn->distances = s.distances;
      knn->k = k;
      knn->k_used = nOut;
      vec0_knn_apply_distance_constraints(knn, idxStr, argc, argv);
      return SQLITE_OK;
    }
    if (sRc != SQLITE_EMPTY) {
      sqlite3_free(s.rowids);
      sqlite3_free(s.distances);
      return vec0_storage_error(p, sRc);
    }
  }
  int rc = vec0_storage_error(p, p->storage->xScan(p->storageHandle, p->numAuxiliaryColumns + col,
                                                   vec0_knn_scan_row, &s));
  if (rc != SQLITE_OK) {
    sqlite3_free(s.rowids);
    sqlite3_free(s.distances);
    return rc;
  }
  memset(knn, 0, sizeof(*knn));
  knn->rowids = s.rowids;
  knn->distances = s.distances;
  knn->k = k;
  knn->k_used = s.n;
  return SQLITE_OK;
}

int vec0Filter_knn(vec0_cursor *pCur, vec0_vtab *p, int idxNum,
                   const char *idxStr, int argc, sqlite3_value **argv) {
  assert(argc == (strlen(idxStr)-1) / 4);
  int rc;
  struct vec0_query_knn_data *knn_data;

  int vectorColumnIdx = idxNum;
  struct VectorColumnDefinition *vector_column =
      &p->vector_columns[vectorColumnIdx];

#if SQLITE_VEC_ENABLE_DISKANN
  // DiskANN dispatch
  if (vector_column->index_type == VEC0_INDEX_TYPE_DISKANN) {
    return vec0Filter_knn_diskann(pCur, p, idxNum, idxStr, argc, argv);
  }
#endif

  struct Array *arrayRowidsIn = NULL;
  sqlite3_stmt *stmtChunks = NULL;
  void *queryVector;
  size_t dimensions;
  enum VectorElementType elementType;
  vector_cleanup queryVectorCleanup = vector_cleanup_noop;
  char *pzError;
  knn_data = sqlite3_malloc(sizeof(*knn_data));
  if (!knn_data) {
    return SQLITE_NOMEM;
  }
  memset(knn_data, 0, sizeof(*knn_data));
  // array of `struct Vec0MetadataIn`, IF there are any `xxx in (...)` metadata constraints
  struct Array * aMetadataIn = NULL;

  int query_idx =-1;
  int k_idx = -1;
  int offset_idx = -1;
  int rowid_in_idx = -1;
  int mmr_lambda_idx = -1;
  for(int i = 0; i < argc; i++) {
    if(idxStr[1 + (i*4)] == VEC0_IDXSTR_KIND_KNN_MATCH) {
      query_idx = i;
    }
    if(idxStr[1 + (i*4)] == VEC0_IDXSTR_KIND_KNN_K) {
      k_idx = i;
    }
    if(idxStr[1 + (i*4)] == VEC0_IDXSTR_KIND_KNN_OFFSET) {
      offset_idx = i;
    }
    if(idxStr[1 + (i*4)] == VEC0_IDXSTR_KIND_KNN_ROWID_IN) {
      rowid_in_idx = i;
    }
    if(idxStr[1 + (i*4)] == VEC0_IDXSTR_KIND_KNN_MMR_LAMBDA) {
      mmr_lambda_idx = i;
    }
  }
  assert(query_idx >= 0);
  assert(k_idx >= 0);

  // make sure the query vector matches the vector column (type dimensions etc.)
  rc = vector_from_value(argv[query_idx], &queryVector, &dimensions, &elementType,
                         &queryVectorCleanup, &pzError);

  if (rc != SQLITE_OK) {
    vtab_set_error(&p->base,
                   "Query vector on the \"%.*s\" column is invalid: %z",
                   vector_column->name_length, vector_column->name, pzError);
    rc = SQLITE_ERROR;
    goto cleanup;
  }
  if (elementType != vector_column->element_type) {
    vtab_set_error(
        &p->base,
        "Query vector for the \"%.*s\" column is expected to be of type "
        "%s, but a %s vector was provided.",
        vector_column->name_length, vector_column->name,
        vector_subtype_name(vector_column->element_type),
        vector_subtype_name(elementType));
    rc = SQLITE_ERROR;
    goto cleanup;
  }
  if (dimensions != vector_column->dimensions) {
    vtab_set_error(
        &p->base,
        "Dimension mismatch for query vector for the \"%.*s\" column. "
        "Expected %d dimensions but received %d.",
        vector_column->name_length, vector_column->name,
        vector_column->dimensions, dimensions);
    rc = SQLITE_ERROR;
    goto cleanup;
  }

  i64 k = sqlite3_value_int64(argv[k_idx]);
  if (vec0_exact_plan(idxStr) &&
      (sqlite3_value_type(argv[k_idx]) != SQLITE_INTEGER || k < 1 ||
       sqlite3_value_type(argv[query_idx]) != SQLITE_BLOB)) {
    vtab_set_error(&p->base,
                   "Expected a float32 BLOB and a positive integer exact_k");
    rc = SQLITE_ERROR;
    goto cleanup;
  }
  if (k < 0) {
    vtab_set_error(
        &p->base, "k value in knn queries must be greater than or equal to 0.");
    rc = SQLITE_ERROR;
    goto cleanup;
  }
#define SQLITE_VEC_VEC0_K_MAX 4096
  if (k > SQLITE_VEC_VEC0_K_MAX) {
    vtab_set_error(
        &p->base,
        "k value in knn query too large, provided %lld and the limit is %lld",
        k, SQLITE_VEC_VEC0_K_MAX);
    rc = SQLITE_ERROR;
    goto cleanup;
  }

  if (k == 0) {
    knn_data->k = 0;
    pCur->knn_data = knn_data;
    pCur->query_plan = VEC0_QUERY_PLAN_KNN;
    rc = SQLITE_OK;
    goto cleanup;
  }

  // `LIMIT n OFFSET m`: SQLite applies the OFFSET (omit = 0), so fetch
  // n + m rows for it to skip into. Negative OFFSET is 0, as in SQLite.
  if (offset_idx >= 0) {
    i64 knn_offset = sqlite3_value_int64(argv[offset_idx]);
    if (knn_offset < 0) {
      knn_offset = 0;
    }
    if (knn_offset > SQLITE_VEC_VEC0_K_MAX - k) {
      vtab_set_error(
          &p->base,
          "k value in knn query too large, provided %lld and the limit is %lld",
          knn_offset >= SQLITE_VEC_VEC0_K_MAX ? knn_offset : k + knn_offset,
          SQLITE_VEC_VEC0_K_MAX);
      rc = SQLITE_ERROR;
      goto cleanup;
    }
    k += knn_offset;
  }

  // MMR: validate lambda and over-fetch candidates
#define SQLITE_VEC_MMR_OVERFETCH_FACTOR 5
  f32 mmr_lambda = -1.0f;
  i64 k_original = k;
  if (mmr_lambda_idx >= 0) {
    mmr_lambda = (f32)sqlite3_value_double(argv[mmr_lambda_idx]);
    if (mmr_lambda < 0.0f || mmr_lambda > 1.0f) {
      vtab_set_error(
          &p->base,
          "mmr_lambda value in knn query must be between 0.0 and 1.0, "
          "provided %f",
          (double)mmr_lambda);
      rc = SQLITE_ERROR;
      goto cleanup;
    }
    if (mmr_lambda < 1.0f) {
      i64 k_internal = k * SQLITE_VEC_MMR_OVERFETCH_FACTOR;
      if (k_internal > SQLITE_VEC_VEC0_K_MAX) k_internal = SQLITE_VEC_VEC0_K_MAX;
      if (k_internal < k) k_internal = k;  // overflow guard
      k = k_internal;
    }
  }

// handle when a `rowid in (...)` operation was provided
// Array of all the rowids that appear in any `rowid in (...)` constraint.
// NULL if none were provided, which means a "full" scan.
#if COMPILER_SUPPORTS_VTAB_IN
  if (rowid_in_idx >= 0) {
    rc = vec0_rowids_in_collect(p, argv[rowid_in_idx], vec0_exact_plan(idxStr),
                                idxStr[2 + rowid_in_idx * 4] == '=', &arrayRowidsIn);
    if (rc != SQLITE_OK) {
      vtab_set_error(&p->base, rc == SQLITE_MISMATCH
                                   ? "exact_k requires integer row IDs"
                                   : "error processing rowid in (...) array");
      goto cleanup;
    }
  }
#endif

  #if COMPILER_SUPPORTS_VTAB_IN
  for(int i = 0; i < argc; i++) {
    if(!(idxStr[1 + (i*4)] == VEC0_IDXSTR_KIND_METADATA_CONSTRAINT && idxStr[1 + (i*4) + 2] == VEC0_METADATA_OPERATOR_IN)) {
      continue;
    }
    int metadata_idx = idxStr[1 + (i*4) + 1]  - 'A';
    if(!aMetadataIn) {
      aMetadataIn = sqlite3_malloc(sizeof(*aMetadataIn));
      if(!aMetadataIn) {
        rc = SQLITE_NOMEM;
        goto cleanup;
      }
      memset(aMetadataIn, 0, sizeof(*aMetadataIn));
      rc = array_init(aMetadataIn, sizeof(struct Vec0MetadataIn), 8);
      if(rc != SQLITE_OK) {
        goto cleanup;
      }
    }

    struct Vec0MetadataIn item;
    memset(&item, 0, sizeof(item));
    item.metadata_idx=metadata_idx;
    item.argv_idx = i;

    switch(p->metadata_columns[metadata_idx].kind) {
      case VEC0_METADATA_COLUMN_KIND_INTEGER: {
        rc = array_init(&item.array, sizeof(i64), 16);
        if(rc != SQLITE_OK) {
          goto cleanup;
        }
        sqlite3_value *entry;
        for (rc = sqlite3_vtab_in_first(argv[i], &entry); rc == SQLITE_OK && entry; rc = sqlite3_vtab_in_next(argv[i], &entry)) {
          i64 v = sqlite3_value_int64(entry);
          rc = array_append(&item.array, &v);
          if (rc != SQLITE_OK) {
            goto cleanup;
          }
        }

        if (rc != SQLITE_DONE) {
          vtab_set_error(&p->base, "Error fetching next value in `x in (...)` integer expression");
          goto cleanup;
        }
        qsort(item.array.z, item.array.length, item.array.element_size, _cmp);

        break;
      }
      case VEC0_METADATA_COLUMN_KIND_TEXT: {
        rc = array_init(&item.array, sizeof(struct Vec0MetadataInTextEntry), 16);
        if(rc != SQLITE_OK) {
          goto cleanup;
        }
        sqlite3_value *entry;
        for (rc = sqlite3_vtab_in_first(argv[i], &entry); rc == SQLITE_OK && entry; rc = sqlite3_vtab_in_next(argv[i], &entry)) {
          const char * s = (const char *) sqlite3_value_text(entry);
          int n = sqlite3_value_bytes(entry);

          struct Vec0MetadataInTextEntry entry;
          entry.zString = sqlite3_mprintf("%.*s", n, s);
          if(!entry.zString) {
            rc = SQLITE_NOMEM;
            goto cleanup;
          }
          entry.n = n;
          rc = array_append(&item.array, &entry);
          if (rc != SQLITE_OK) {
            goto cleanup;
          }
        }

        if (rc != SQLITE_DONE) {
          vtab_set_error(&p->base, "Error fetching next value in `x in (...)` text expression");
          goto cleanup;
        }

        break;
      }
      default: {
        vtab_set_error(&p->base, "Internal sqlite-vec error");
        goto cleanup;
      }
    }

    rc = array_append(aMetadataIn, &item);
    if(rc != SQLITE_OK) {
      goto cleanup;
    }
  }
  #endif

#if SQLITE_VEC_ENABLE_RESCORE
  // Dispatch to rescore KNN path if this vector column has rescore enabled
  if (vector_column->index_type == VEC0_INDEX_TYPE_RESCORE) {
    rc = rescore_knn(p, pCur, vector_column, vectorColumnIdx, arrayRowidsIn,
                     aMetadataIn, idxStr, argc, argv, queryVector, k, knn_data);
    if (rc != SQLITE_OK) {
      goto cleanup;
    }
    pCur->knn_data = knn_data;
    pCur->query_plan = VEC0_QUERY_PLAN_KNN;
    rc = SQLITE_OK;
    goto cleanup;
  }
#endif

  if (p->storage && vector_column->index_type == VEC0_INDEX_TYPE_FLAT) {
    rc = vec0_knn_storage(p, vectorColumnIdx, queryVector, arrayRowidsIn, k, idxStr,
                          argc, argv, knn_data);
    if (rc != SQLITE_OK) {
      goto cleanup;
    }
    pCur->knn_data = knn_data;
    pCur->query_plan = VEC0_QUERY_PLAN_KNN;
    rc = SQLITE_OK;
    goto cleanup;
  }

#if SQLITE_VEC_ENABLE_HNSW
  if (vector_column->index_type == VEC0_INDEX_TYPE_HNSW) {
    rc = hnsw_query_knn(p, vectorColumnIdx, queryVector, arrayRowidsIn, k, knn_data);
    if (rc != SQLITE_OK) {
      goto cleanup;
    }
    vec0_knn_apply_distance_constraints(knn_data, idxStr, argc, argv);
    pCur->knn_data = knn_data;
    pCur->query_plan = VEC0_QUERY_PLAN_KNN;
    rc = SQLITE_OK;
    goto cleanup;
  }
#endif

#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  // IVF dispatch: if vector column has IVF, use IVF query instead of chunk scan
  if (vector_column->index_type == VEC0_INDEX_TYPE_IVF) {
    rc = ivf_query_knn(p, vectorColumnIdx, queryVector,
                       (int)vector_column_byte_size(*vector_column),
                       arrayRowidsIn, k, knn_data);
    if (rc != SQLITE_OK) {
      goto cleanup;
    }
    vec0_knn_apply_distance_constraints(knn_data, idxStr, argc, argv);
    pCur->knn_data = knn_data;
    pCur->query_plan = VEC0_QUERY_PLAN_KNN;
    rc = SQLITE_OK;
    goto cleanup;
  }
#endif

  const struct Array *gather = NULL;
#if SQLITE_VEC_ENABLE_WIDE_COSINE
  if (vec0_wide_cosine_plan(vector_column, idxStr, argc)) gather = arrayRowidsIn;
#endif
  rc = vec0_chunks_iter(p, idxStr, argc, argv, gather, &stmtChunks);
  if (rc != SQLITE_OK) {
    // IMP: V06942_23781
    vtab_set_error(&p->base, "Error preparing stmtChunk: %s",
                   sqlite3_errmsg(p->db));
    goto cleanup;
  }

  i64 *topk_rowids = NULL;
  f32 *topk_distances = NULL;
  i64 k_used = 0;
  rc = vec0Filter_knn_chunks_iter(p, stmtChunks, vector_column, vectorColumnIdx,
                                  arrayRowidsIn, aMetadataIn, idxStr, argc, argv, queryVector, k, &topk_rowids,
                                  &topk_distances, &k_used);
  if (rc != SQLITE_OK) {
    goto cleanup;
  }

  // MMR reranking: select diverse subset from over-fetched candidates
  if (mmr_lambda >= 0.0f && mmr_lambda < 1.0f && k_used > k_original) {
    i64 n_selected = 0;
    rc = vec0_mmr_rerank(p, vectorColumnIdx, vector_column,
                         topk_rowids, topk_distances, k_used, k_original,
                         mmr_lambda, &n_selected);
    if (rc != SQLITE_OK) goto cleanup;
    k_used = n_selected;
    k = k_original;
  }

  knn_data->current_idx = 0;
  knn_data->k = k;
  knn_data->rowids = topk_rowids;
  knn_data->distances = topk_distances;
  knn_data->exact_order = vec0_exact_plan(idxStr);
  knn_data->k_used = k_used;

  pCur->knn_data = knn_data;
  pCur->query_plan = VEC0_QUERY_PLAN_KNN;
  rc = SQLITE_OK;

cleanup:
  sqlite3_finalize(stmtChunks);
  array_cleanup(arrayRowidsIn);
  sqlite3_free(arrayRowidsIn);
  queryVectorCleanup(queryVector);
  if(aMetadataIn) {
    for(size_t i = 0; i < aMetadataIn->length; i++) {
      struct Vec0MetadataIn* item = &((struct Vec0MetadataIn *) aMetadataIn->z)[i];
      for(size_t j = 0; j < item->array.length; j++) {
        if(p->metadata_columns[item->metadata_idx].kind == VEC0_METADATA_COLUMN_KIND_TEXT) {
          struct Vec0MetadataInTextEntry entry = ((struct Vec0MetadataInTextEntry*)item->array.z)[j];
          sqlite3_free(entry.zString);
        }
      }
      array_cleanup(&item->array);
    }
    array_cleanup(aMetadataIn);
  }

  sqlite3_free(aMetadataIn);

  if (rc != SQLITE_OK) {
    sqlite3_free(knn_data);
  }

  return rc;
}

static int vec0Filter_fullscan(vec0_vtab *p, vec0_cursor *pCur,
                              const char *idxStr, int argc, sqlite3_value **argv) {
  int rc;
  char *zSql;
  struct vec0_query_fullscan_data *fullscan_data;

  fullscan_data = sqlite3_malloc(sizeof(*fullscan_data));
  if (!fullscan_data) {
    return SQLITE_NOMEM;
  }
  memset(fullscan_data, 0, sizeof(*fullscan_data));

  // Only integer bounds have the same comparison semantics on the visible
  // ID and the shadow INTEGER PRIMARY KEY. Never coerce a residual predicate.
  i64 lo = INT64_MIN, hi = INT64_MAX;
  for (int i = 0; i < argc; i++) {
    if (sqlite3_value_type(argv[i]) != SQLITE_INTEGER) continue;
    if (idxStr[1 + i * 4] == '>') lo = sqlite3_value_int64(argv[i]);
    if (idxStr[1 + i * 4] == '<') hi = sqlite3_value_int64(argv[i]);
  }
  int bounded = lo != INT64_MIN || hi != INT64_MAX;
  zSql = sqlite3_mprintf(" SELECT rowid "
                         " FROM " VEC0_SHADOW_ROWIDS_NAME
                         "%s ORDER by chunk_id, chunk_offset ",
                         p->schemaName, p->tableName,
                         bounded ? " WHERE rowid BETWEEN ? AND ?" : "");
  if (!zSql) {
    rc = SQLITE_NOMEM;
    goto error;
  }
  rc = sqlite3_prepare_v2(p->db, zSql, -1, &fullscan_data->rowids_stmt, NULL);
  sqlite3_free(zSql);
  if (rc != SQLITE_OK) {
    // IMP: V09901_26739
    vtab_set_error(&p->base, "Error preparing rowid scan: %s",
                   sqlite3_errmsg(p->db));
    goto error;
  }

  if (bounded) {
    rc = sqlite3_bind_int64(fullscan_data->rowids_stmt, 1, lo);
    if (rc != SQLITE_OK) goto error;
    rc = sqlite3_bind_int64(fullscan_data->rowids_stmt, 2, hi);
    if (rc != SQLITE_OK) goto error;
  }
  rc = sqlite3_step(fullscan_data->rowids_stmt);

  // DONE when there's no rowids, ROW when there are, both "success"
  if (!(rc == SQLITE_ROW || rc == SQLITE_DONE)) {
    goto error;
  }

  fullscan_data->done = rc == SQLITE_DONE;
  pCur->query_plan = VEC0_QUERY_PLAN_FULLSCAN;
  pCur->fullscan_data = fullscan_data;
  return SQLITE_OK;

error:
  vec0_query_fullscan_data_clear(fullscan_data);
  sqlite3_free(fullscan_data);
  return rc;
}

int vec0Filter_point(vec0_cursor *pCur, vec0_vtab *p, int argc,
                     sqlite3_value **argv) {
  int rc;
  assert(argc == 1);
  i64 rowid;
  struct vec0_query_point_data *point_data = NULL;

  point_data = sqlite3_malloc(sizeof(*point_data));
  if (!point_data) {
    rc = SQLITE_NOMEM;
    goto error;
  }
  memset(point_data, 0, sizeof(*point_data));

  if (p->pkIsText) {
    rc = vec0_rowid_from_id(p, argv[0], &rowid);
    if (rc == SQLITE_EMPTY) {
      goto eof;
    }
    if (rc != SQLITE_OK) {
      goto error;
    }
  } else {
    // The plan sets omit=1, so SQLite will not recheck. Reject values that no
    // integer ID can equal: sqlite3_value_int64() would turn NULL into 0.
    int type = sqlite3_value_numeric_type(argv[0]);
    rowid = sqlite3_value_int64(argv[0]);
    if (type != SQLITE_INTEGER) {
      double real = sqlite3_value_double(argv[0]);
      if (type != SQLITE_FLOAT || real != (double)rowid ||
          real >= 9223372036854775808.0) {
        goto eof;
      }
    }
  }

  for (int i = 0; i < p->numVectorColumns; i++) {
    rc = vec0_get_vector_data(p, rowid, i, &point_data->vectors[i], NULL);
    if (rc == SQLITE_EMPTY) {
      goto eof;
    }
    if (rc != SQLITE_OK) {
      goto error;
    }
  }

  point_data->rowid = rowid;
  point_data->done = 0;
  pCur->point_data = point_data;
  pCur->query_plan = VEC0_QUERY_PLAN_POINT;
  return SQLITE_OK;

eof:
  point_data->rowid = rowid;
  point_data->done = 1;
  pCur->point_data = point_data;
  pCur->query_plan = VEC0_QUERY_PLAN_POINT;
  return SQLITE_OK;

error:
  vec0_query_point_data_clear(point_data);
  sqlite3_free(point_data);
  return rc;
}

static int vec0Filter(sqlite3_vtab_cursor *pVtabCursor, int idxNum,
                      const char *idxStr, int argc, sqlite3_value **argv) {
  vec0_vtab *p = (vec0_vtab *)pVtabCursor->pVtab;
  vec0_cursor *pCur = (vec0_cursor *)pVtabCursor;
  vec0_cursor_clear(pCur);
  int frc = vec0_flat_flush(p);
  if (frc != SQLITE_OK) return frc;
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  int rc = ivf_flush(p);
  if (rc != SQLITE_OK) return rc;
#endif

  int idxStrLength = strlen(idxStr);
  if(idxStrLength <= 0) {
    return SQLITE_ERROR;
  }
  if((idxStrLength-1) % 4 != 0) {
    return SQLITE_ERROR;
  }
  int numValueEntries = (idxStrLength-1) / 4;
  if(numValueEntries != argc) {
    return SQLITE_ERROR;
  }

  char query_plan = idxStr[0];
  switch(query_plan) {
    case VEC0_QUERY_PLAN_FULLSCAN:
      return vec0Filter_fullscan(p, pCur, idxStr, argc, argv);
    case VEC0_QUERY_PLAN_KNN:
      return vec0Filter_knn(pCur, p, idxNum, idxStr, argc, argv);
    case VEC0_QUERY_PLAN_POINT:
      return vec0Filter_point(pCur, p, argc, argv);
    default:
      vtab_set_error(pVtabCursor->pVtab, "unknown idxStr '%s'", idxStr);
      return SQLITE_ERROR;
  }
}

static int vec0Rowid(sqlite3_vtab_cursor *cur, sqlite_int64 *pRowid) {
  vec0_cursor *pCur = (vec0_cursor *)cur;
  switch (pCur->query_plan) {
  case VEC0_QUERY_PLAN_FULLSCAN: {
    *pRowid = sqlite3_column_int64(pCur->fullscan_data->rowids_stmt, 0);
    return SQLITE_OK;
  }
  case VEC0_QUERY_PLAN_POINT: {
    *pRowid = pCur->point_data->rowid;
    return SQLITE_OK;
  }
  case VEC0_QUERY_PLAN_KNN: {
    vtab_set_error(cur->pVtab,
                   "Internal sqlite-vec error: expected point query plan in "
                   "vec0Rowid, found %d",
                   pCur->query_plan);
    return SQLITE_ERROR;
  }
  }
  return SQLITE_ERROR;
}

static int vec0Next(sqlite3_vtab_cursor *cur) {
  vec0_cursor *pCur = (vec0_cursor *)cur;
  switch (pCur->query_plan) {
  case VEC0_QUERY_PLAN_FULLSCAN: {
    if (!pCur->fullscan_data) {
      return SQLITE_ERROR;
    }
    int rc = sqlite3_step(pCur->fullscan_data->rowids_stmt);
    if (rc == SQLITE_DONE) {
      pCur->fullscan_data->done = 1;
      return SQLITE_OK;
    }
    if (rc == SQLITE_ROW) {
      return SQLITE_OK;
    }
    return SQLITE_ERROR;
  }
  case VEC0_QUERY_PLAN_KNN: {
    if (!pCur->knn_data) {
      return SQLITE_ERROR;
    }

    pCur->knn_data->current_idx++;
    return SQLITE_OK;
  }
  case VEC0_QUERY_PLAN_POINT: {
    if (!pCur->point_data) {
      return SQLITE_ERROR;
    }
    pCur->point_data->done = 1;
    return SQLITE_OK;
  }
  }
  return SQLITE_ERROR;
}

static int vec0Eof(sqlite3_vtab_cursor *cur) {
  vec0_cursor *pCur = (vec0_cursor *)cur;
  switch (pCur->query_plan) {
  case VEC0_QUERY_PLAN_FULLSCAN: {
    if (!pCur->fullscan_data) {
      return 1;
    }
    return pCur->fullscan_data->done;
  }
  case VEC0_QUERY_PLAN_KNN: {
    if (!pCur->knn_data) {
      return 1;
    }
    // return (pCur->knn_data->current_idx >= pCur->knn_data->k) ||
    // (pCur->knn_data->distances[pCur->knn_data->current_idx] == FLT_MAX);
    return (pCur->knn_data->current_idx >= pCur->knn_data->k_used);
  }
  case VEC0_QUERY_PLAN_POINT: {
    if (!pCur->point_data) {
      return 1;
    }
    return pCur->point_data->done;
  }
  }
  return 1;
}

/**
 * @brief Read the vector of the full scan's current row from a flat column,
 * through the handle the scan keeps on the row's chunk.
 *
 * The scan visits rows in (chunk_id, chunk_offset) order, so the handle moves
 * to the next chunk with sqlite3_blob_reopen() once per chunk. A write that
 * replaces the chunk's row expires the handle, and sqlite3_blob_read() answers
 * SQLITE_ABORT (https://sqlite.org/c3ref/blob_open.html). A rollback of a
 * transaction that changed the schema invalidates it, and both
 * sqlite3_blob_read() and sqlite3_blob_reopen() answer SQLITE_ABORT_ROLLBACK
 * when the connection has extended result codes on. Either way the read is
 * retried once on a newly opened handle.
 *
 * The row's position is looked up here rather than taken from the scan's
 * statement: that statement sorts every row when the scan starts, so its
 * positions miss a delete, insert or optimize the same connection runs during
 * the scan.
 *
 * @param outVector set to a buffer the caller frees with sqlite3_free()
 */
static int vec0_fullscan_read_vector(vec0_vtab *p,
                                     struct vec0_query_fullscan_data *f,
                                     int vector_idx, void **outVector,
                                     int *outVectorSize) {
  i64 rowid = sqlite3_column_int64(f->rowids_stmt, 0);
  i64 chunk_id;
  i64 chunk_offset;
  int rc = vec0_get_chunk_position(p, rowid, NULL, &chunk_id, &chunk_offset);
  if (rc == SQLITE_EMPTY) {
    vtab_set_error(&p->base, "Could not find a row with rowid %lld", rowid);
    return SQLITE_ERROR;
  }
  if (rc != SQLITE_OK) {
    return rc;
  }
  int size = vector_column_byte_size(p->vector_columns[vector_idx]);
  void *buf = sqlite3_malloc(size);
  if (!buf) {
    return SQLITE_NOMEM;
  }

  sqlite3_blob **blob = &f->vectorBlobs[vector_idx];
  rc = SQLITE_ABORT;
  for (int attempt = 0; attempt < 2 && (rc & 0xff) == SQLITE_ABORT; attempt++) {
    if (*blob && f->vectorBlobChunkIds[vector_idx] != chunk_id) {
      rc = sqlite3_blob_reopen(*blob, chunk_id);
      if (rc != SQLITE_OK) {
        sqlite3_blob_close(*blob);
        *blob = NULL;
      }
      // An invalidated handle is replaced below; any other failure, such as
      // SQLITE_INTERRUPT, fails the read.
      if (rc != SQLITE_OK && (rc & 0xff) != SQLITE_ABORT) {
        sqlite3_free(buf);
        vtab_set_error(
            &p->base,
            "Could not fetch vector data for %lld, opening blob failed", rowid);
        return SQLITE_ERROR;
      }
    }
    if (!*blob) {
      rc = sqlite3_blob_open(p->db, p->schemaName,
                             p->shadowVectorChunksNames[vector_idx], "vectors",
                             chunk_id, 0, blob);
      if (rc != SQLITE_OK) {
        *blob = NULL;
        sqlite3_free(buf);
        vtab_set_error(
            &p->base,
            "Could not fetch vector data for %lld, opening blob failed", rowid);
        return SQLITE_ERROR;
      }
    }
    f->vectorBlobChunkIds[vector_idx] = chunk_id;
    rc = sqlite3_blob_read(*blob, buf, size, chunk_offset * size);
    if ((rc & 0xff) == SQLITE_ABORT) {
      sqlite3_blob_close(*blob);
      *blob = NULL;
    }
  }
  if (rc != SQLITE_OK) {
    sqlite3_free(buf);
    vtab_set_error(
        &p->base,
        "Could not fetch vector data for %lld, reading from blob failed",
        rowid);
    return SQLITE_ERROR;
  }
  *outVector = buf;
  *outVectorSize = size;
  return SQLITE_OK;
}

static int vec0Column_fullscan(vec0_vtab *pVtab, vec0_cursor *pCur,
                               sqlite3_context *context, int i) {
  if (!pCur->fullscan_data) {
    sqlite3_result_error(
        context, "Internal sqlite-vec error: fullscan_data is NULL.", -1);
    return SQLITE_ERROR;
  }
  i64 rowid = sqlite3_column_int64(pCur->fullscan_data->rowids_stmt, 0);
  if (i == VEC0_COLUMN_ID) {
    return vec0_result_id(pVtab, context, rowid);
  }
  else if (vec0_column_idx_is_vector(pVtab, i)) {
    void *v;
    int sz;
    int vector_idx = vec0_column_idx_to_vector_idx(pVtab, i);
    // Only a flat column keeps its vectors in _vector_chunks; the other index
    // types keep them in tables of their own, read per row.
    int rc =
        vec0_column_in_chunks(pVtab, vector_idx)
            ? vec0_fullscan_read_vector(pVtab, pCur->fullscan_data, vector_idx,
                                        &v, &sz)
            : vec0_get_vector_data(pVtab, rowid, vector_idx, &v, &sz);
    if (rc != SQLITE_OK) {
      return rc;
    }
    sqlite3_result_blob(context, v, sz, sqlite3_free);
    sqlite3_result_subtype(context,
                           pVtab->vector_columns[vector_idx].element_type);

  }
  else if (i == vec0_column_distance_idx(pVtab)) {
    sqlite3_result_null(context);
  }
  else if(vec0_column_idx_is_partition(pVtab, i)) {
    // Leave untouched keys unset so xUpdate can distinguish them from SET.
    if (sqlite3_vtab_nochange(context)) {
      return SQLITE_OK;
    }
    int partition_idx = vec0_column_idx_to_partition_idx(pVtab, i);
    sqlite3_value * v;
    int rc = vec0_get_partition_value_for_rowid(pVtab, rowid, partition_idx, &v);
    if(rc == SQLITE_OK) {
      sqlite3_result_value(context, v);
      sqlite3_value_free(v);
    }else {
      sqlite3_result_error_code(context, rc);
    }
  }
  else if(vec0_column_idx_is_auxiliary(pVtab, i)) {
    int auxiliary_idx = vec0_column_idx_to_auxiliary_idx(pVtab, i);
    vec0_result_auxiliary(pVtab, context, rowid, auxiliary_idx);
  }

  else if(vec0_column_idx_is_metadata(pVtab, i)) {
    if(sqlite3_vtab_nochange(context)) {
      return SQLITE_OK;
    }
    int metadata_idx = vec0_column_idx_to_metadata_idx(pVtab, i);
    int rc = vec0_result_metadata_value_for_rowid(pVtab, rowid, metadata_idx, context);
    if(rc != SQLITE_OK) {
      // IMP: V15466_32305
      const char * zErr = sqlite3_mprintf(
        "Could not extract metadata value for column %.*s at rowid %lld",
        pVtab->metadata_columns[metadata_idx].name_length,
        pVtab->metadata_columns[metadata_idx].name, rowid
      );
      if(zErr) {
        sqlite3_result_error(context, zErr, -1);
        sqlite3_free((void *) zErr);
      }else {
        sqlite3_result_error_nomem(context);
      }
    }
  }

  return SQLITE_OK;
}

static int vec0Column_point(vec0_vtab *pVtab, vec0_cursor *pCur,
                            sqlite3_context *context, int i) {
  if (!pCur->point_data) {
    sqlite3_result_error(context,
                         "Internal sqlite-vec error: point_data is NULL.", -1);
    return SQLITE_ERROR;
  }
  if (i == VEC0_COLUMN_ID) {
    return vec0_result_id(pVtab, context, pCur->point_data->rowid);
  }
  else if (i == vec0_column_distance_idx(pVtab)) {
    sqlite3_result_null(context);
    return SQLITE_OK;
  }
  else if (vec0_column_idx_is_vector(pVtab, i)) {
    if (sqlite3_vtab_nochange(context)) {
      sqlite3_result_null(context);
      return SQLITE_OK;
    }
    int vector_idx = vec0_column_idx_to_vector_idx(pVtab, i);
    sqlite3_result_blob(
        context, pCur->point_data->vectors[vector_idx],
        vector_column_byte_size(pVtab->vector_columns[vector_idx]),
        SQLITE_TRANSIENT);
    sqlite3_result_subtype(context,
                           pVtab->vector_columns[vector_idx].element_type);
    return SQLITE_OK;
  }
  else if(vec0_column_idx_is_partition(pVtab, i)) {
    if(sqlite3_vtab_nochange(context)) {
      return SQLITE_OK;
    }
    int partition_idx = vec0_column_idx_to_partition_idx(pVtab, i);
    i64 rowid = pCur->point_data->rowid;
    sqlite3_value * v;
    int rc = vec0_get_partition_value_for_rowid(pVtab, rowid, partition_idx, &v);
    if(rc == SQLITE_OK) {
      sqlite3_result_value(context, v);
      sqlite3_value_free(v);
    }else {
      sqlite3_result_error_code(context, rc);
    }
  }
  else if(vec0_column_idx_is_auxiliary(pVtab, i)) {
    if(sqlite3_vtab_nochange(context)) {
      return SQLITE_OK;
    }
    i64 rowid = pCur->point_data->rowid;
    int auxiliary_idx = vec0_column_idx_to_auxiliary_idx(pVtab, i);
    vec0_result_auxiliary(pVtab, context, rowid, auxiliary_idx);
  }

  else if(vec0_column_idx_is_metadata(pVtab, i)) {
    if(sqlite3_vtab_nochange(context)) {
      return SQLITE_OK;
    }
    i64 rowid = pCur->point_data->rowid;
    int metadata_idx = vec0_column_idx_to_metadata_idx(pVtab, i);
    int rc = vec0_result_metadata_value_for_rowid(pVtab, rowid, metadata_idx, context);
    if(rc != SQLITE_OK) {
      const char * zErr = sqlite3_mprintf(
        "Could not extract metadata value for column %.*s at rowid %lld",
        pVtab->metadata_columns[metadata_idx].name_length,
        pVtab->metadata_columns[metadata_idx].name, rowid
      );
      if(zErr) {
        sqlite3_result_error(context, zErr, -1);
        sqlite3_free((void *) zErr);
      }else {
        sqlite3_result_error_nomem(context);
      }
    }
  }

  return SQLITE_OK;
}

/**
 * Defer storage provider batch prefetch until SQLite first requests a
 * provider-backed column value (vector or auxiliary) from the KNN cursor.
 * Queries selecting only rowid, distance, partition, or metadata skip it.
 */
static int vec0_knn_ensure_prefetched(vec0_vtab *pVtab,
                                      struct vec0_query_knn_data *knn,
                                      sqlite3_context *context) {
  if (knn->prefetched || !pVtab->storage || !pVtab->storage->xPrefetch) {
    return SQLITE_OK;
  }
  knn->prefetched = 1;
  if (knn->current_idx >= knn->k_used) {
    return SQLITE_OK;
  }
  int rc = vec0_storage_error(
      pVtab, pVtab->storage->xPrefetch(pVtab->storageHandle,
                                       knn->rowids + knn->current_idx,
                                       (int)(knn->k_used - knn->current_idx)));
  if (rc != SQLITE_OK) {
    if (pVtab->base.zErrMsg) {
      sqlite3_result_error(context, pVtab->base.zErrMsg, -1);
    }
    sqlite3_result_error_code(context, rc);
  }
  return rc;
}

static int vec0Column_knn(vec0_vtab *pVtab, vec0_cursor *pCur,
                          sqlite3_context *context, int i) {
  if (!pCur->knn_data) {
    sqlite3_result_error(context,
                         "Internal sqlite-vec error: knn_data is NULL.", -1);
    return SQLITE_ERROR;
  }
  if (i == VEC0_COLUMN_ID) {
    i64 rowid = pCur->knn_data->rowids[pCur->knn_data->current_idx];
    return vec0_result_id(pVtab, context, rowid);
  }
  else if (i == vec0_column_distance_idx(pVtab)) {
    sqlite3_result_double(
        context, pCur->knn_data->distances[pCur->knn_data->current_idx]);
    return SQLITE_OK;
  }
  else if (vec0_column_idx_is_vector(pVtab, i)) {
    int rc = vec0_knn_ensure_prefetched(pVtab, pCur->knn_data, context);
    if (rc != SQLITE_OK) {
      return rc;
    }
    void *out;
    int sz;
    int vector_idx = vec0_column_idx_to_vector_idx(pVtab, i);
    rc = vec0_get_vector_data(
        pVtab, pCur->knn_data->rowids[pCur->knn_data->current_idx], vector_idx,
        &out, &sz);
    if (rc != SQLITE_OK) {
      return rc;
    }
    sqlite3_result_blob(context, out, sz, sqlite3_free);
    sqlite3_result_subtype(context,
                           pVtab->vector_columns[vector_idx].element_type);
    return SQLITE_OK;
  }
  else if(vec0_column_idx_is_partition(pVtab, i)) {
    int partition_idx = vec0_column_idx_to_partition_idx(pVtab, i);
    i64 rowid = pCur->knn_data->rowids[pCur->knn_data->current_idx];
    sqlite3_value * v;
    int rc = vec0_get_partition_value_for_rowid(pVtab, rowid, partition_idx, &v);
    if(rc == SQLITE_OK) {
      sqlite3_result_value(context, v);
      sqlite3_value_free(v);
    }else {
      sqlite3_result_error_code(context, rc);
    }
  }
  else if(vec0_column_idx_is_auxiliary(pVtab, i)) {
    int rc = vec0_knn_ensure_prefetched(pVtab, pCur->knn_data, context);
    if (rc != SQLITE_OK) {
      return rc;
    }
    int auxiliary_idx = vec0_column_idx_to_auxiliary_idx(pVtab, i);
    i64 rowid = pCur->knn_data->rowids[pCur->knn_data->current_idx];
    vec0_result_auxiliary(pVtab, context, rowid, auxiliary_idx);
  }

  else if(vec0_column_idx_is_metadata(pVtab, i)) {
    int metadata_idx = vec0_column_idx_to_metadata_idx(pVtab, i);
    i64 rowid = pCur->knn_data->rowids[pCur->knn_data->current_idx];
    int rc = vec0_result_metadata_value_for_rowid(pVtab, rowid, metadata_idx, context);
    if(rc != SQLITE_OK) {
      const char * zErr = sqlite3_mprintf(
        "Could not extract metadata value for column %.*s at rowid %lld",
        pVtab->metadata_columns[metadata_idx].name_length,
        pVtab->metadata_columns[metadata_idx].name, rowid
      );
      if(zErr) {
        sqlite3_result_error(context, zErr, -1);
        sqlite3_free((void *) zErr);
      }else {
        sqlite3_result_error_nomem(context);
      }
    }
  }

  return SQLITE_OK;
}

static int vec0Column(sqlite3_vtab_cursor *cur, sqlite3_context *context,
                      int i) {
  vec0_cursor *pCur = (vec0_cursor *)cur;
  vec0_vtab *pVtab = (vec0_vtab *)cur->pVtab;
  int rc = vec0_flat_flush(pVtab);
  if (rc != SQLITE_OK) return rc;
  if (pVtab->exact_columns && i == vec0_exact_k_idx(pVtab)) {
    sqlite3_result_null(context);
    return SQLITE_OK;
  }
  if (pVtab->exact_columns && i == vec0_exact_rank_idx(pVtab)) {
    if (pCur->query_plan != VEC0_QUERY_PLAN_KNN || !pCur->knn_data ||
        !pCur->knn_data->exact_order) {
      sqlite3_result_null(context);
      return SQLITE_OK;
    }
    sqlite3_result_int64(context, 1 + pCur->knn_data->current_idx);
    return SQLITE_OK;
  }
  switch (pCur->query_plan) {
  case VEC0_QUERY_PLAN_FULLSCAN: {
    return vec0Column_fullscan(pVtab, pCur, context, i);
  }
  case VEC0_QUERY_PLAN_KNN: {
    return vec0Column_knn(pVtab, pCur, context, i);
  }
  case VEC0_QUERY_PLAN_POINT: {
    return vec0Column_point(pVtab, pCur, context, i);
  }
  }
  return SQLITE_OK;
}

/**
 * @brief Handles the "insert rowid" step of a row insert operation of a vec0
 * table.
 *
 * This function will insert a new row into the _rowids vec0 shadow table.
 *
 * @param p: virtual table
 * @param idValue: Value containing the inserted rowid/id value.
 * @param rowid: Output rowid, will point to the "real" i64 rowid
 * value that was inserted
 * @return int SQLITE_OK on success, error code on failure
 */
int vec0Update_InsertRowidStep(vec0_vtab *p, sqlite3_value *idValue,
                               i64 *rowid) {

  /**
   * An insert into a vec0 table can happen a few different ways:
   *  1) With default INTEGER primary key: With a supplied i64 rowid
   *  2) With default INTEGER primary key: WITHOUT a supplied rowid
   *  3) With TEXT primary key: supplied text rowid
   */

  int rc;

  // Option 3: vtab has a user-defined TEXT primary key, so ensure a text value
  // is provided.
  if (p->pkIsText) {
    if (sqlite3_value_type(idValue) != SQLITE_TEXT) {
      // IMP: V04200_21039
      vtab_set_error(&p->base,
                     "The %s virtual table was declared with a TEXT primary "
                     "key, but a non-TEXT value was provided in an INSERT.",
                     p->tableName);
      return SQLITE_ERROR;
    }

    return vec0_rowids_insert_id(p, idValue, rowid);
  }

  // Option 1: User supplied a i64 rowid
  if (sqlite3_value_type(idValue) == SQLITE_INTEGER) {
    i64 suppliedRowid = sqlite3_value_int64(idValue);
    rc = vec0_rowids_insert_rowid(p, suppliedRowid);
    if (rc == SQLITE_OK) {
      *rowid = suppliedRowid;
    }
    return rc;
  }

  // Option 2: User did not suppled a rowid

  if (sqlite3_value_type(idValue) != SQLITE_NULL) {
    // IMP: V30855_14925
    vtab_set_error(&p->base,
                   "Only integers are allows for primary key values on %s",
                   p->tableName);
    return SQLITE_ERROR;
  }
  // NULL to get next auto-incremented value
  return vec0_rowids_insert_id(p, NULL, rowid);
}

/**
 * @brief Determines the "next available" chunk position for a newly inserted
 * vec0 row.
 *
 * This operation may insert a new "blank" chunk the _chunks table, if there is
 * no more space in previous chunks.
 *
 * @param p: virtual table
 * @param partitionKeyValues: array of partition key column values, to constrain
 * against any partition key columns.
 * @param chunk_rowid: Output rowid of the chunk in the _chunks virtual table
 * that has the avialabiity.
 * @param chunk_offset: Output the index of the available space insert the
 * chunk, based on the index of the first available validity bit.
 * @param pBlobValidity: Output blob of the validity column of the available
 * chunk. Will be opened with read/write permissions.
 * @param pValidity: Output buffer of the original chunk's validity column.
 *    Needs to be cleaned up with sqlite3_free().
 * @return int SQLITE_OK on success, error code on failure
 */
int vec0Update_InsertNextAvailableStep(
    vec0_vtab *p,
    sqlite3_value ** partitionKeyValues,
    i64 *chunk_rowid, i64 *chunk_offset,
    sqlite3_blob **blobChunksValidity,
    const unsigned char **bufferChunksValidity) {

  int rc;
  i64 validitySize;
  *chunk_offset = -1;

  rc = vec0_get_latest_chunk_rowid(p, chunk_rowid, partitionKeyValues);
  if(rc == SQLITE_EMPTY) {
    goto done;
  }
  if (rc != SQLITE_OK) {
    goto cleanup;
  }

  rc = sqlite3_blob_open(p->db, p->schemaName, p->shadowChunksName, "validity",
                         *chunk_rowid, 1, blobChunksValidity);
  if (rc != SQLITE_OK) {
    // IMP: V22053_06123
    vtab_set_error(&p->base,
                   VEC_INTERAL_ERROR
                   "could not open validity blob on %s.%s.%lld",
                   p->schemaName, p->shadowChunksName, *chunk_rowid);
    goto cleanup;
  }

  validitySize = sqlite3_blob_bytes(*blobChunksValidity);
  if (validitySize != p->chunk_size / CHAR_BIT) {
    // IMP: V29362_13432
    vtab_set_error(&p->base,
                   VEC_INTERAL_ERROR
                   "validity blob size mismatch on "
                   "%s.%s.%lld, expected %lld but received %lld.",
                   p->schemaName, p->shadowChunksName, *chunk_rowid,
                   (i64)(p->chunk_size / CHAR_BIT), validitySize);
    rc = SQLITE_ERROR;
    goto cleanup;
  }

  *bufferChunksValidity = sqlite3_malloc(validitySize);
  if (!(*bufferChunksValidity)) {
    vtab_set_error(&p->base, VEC_INTERAL_ERROR
                   "Could not allocate memory for validity bitmap");
    rc = SQLITE_NOMEM;
    goto cleanup;
  }

  rc = sqlite3_blob_read(*blobChunksValidity, (void *)*bufferChunksValidity,
                         validitySize, 0);

  if (rc != SQLITE_OK) {
    vtab_set_error(&p->base,
                   VEC_INTERAL_ERROR
                   "Could not read validity bitmap for %s.%s.%lld",
                   p->schemaName, p->shadowChunksName, *chunk_rowid);
    goto cleanup;
  }

  // find the next available offset, ie first `0` in the bitmap.
  for (int i = 0; i < validitySize; i++) {
    if ((*bufferChunksValidity)[i] == 0b11111111)
      continue;
    for (int j = 0; j < CHAR_BIT; j++) {
      if (((((*bufferChunksValidity)[i] >> j) & 1) == 0)) {
        *chunk_offset = (i * CHAR_BIT) + j;
        goto done;
      }
    }
  }

done:
  // latest chunk was full, so need to create a new one
  if (*chunk_offset == -1) {
    rc = vec0_new_chunk(p, partitionKeyValues, chunk_rowid);
    if (rc != SQLITE_OK) {
      // IMP: V08441_25279
      vtab_set_error(&p->base,
                     VEC_INTERAL_ERROR "Could not insert a new vector chunk");
      rc = SQLITE_ERROR; // otherwise raises a DatabaseError and not operational
                         // error?
      goto cleanup;
    }
    *chunk_offset = 0;

    // blobChunksValidity and pValidity are stale, pointing to the previous
    // (full) chunk. to re-assign them
    rc = sqlite3_blob_close(*blobChunksValidity);
    sqlite3_free((void *)*bufferChunksValidity);
    *blobChunksValidity = NULL;
    *bufferChunksValidity = NULL;
    if (rc != SQLITE_OK) {
      vtab_set_error(&p->base, VEC_INTERAL_ERROR
                     "unknown error, blobChunksValidity could not be closed, "
                     "please file an issue.");
      rc = SQLITE_ERROR;
      goto cleanup;
    }

    rc = sqlite3_blob_open(p->db, p->schemaName, p->shadowChunksName,
                           "validity", *chunk_rowid, 1, blobChunksValidity);
    if (rc != SQLITE_OK) {
      vtab_set_error(
          &p->base,
          VEC_INTERAL_ERROR
          "Could not open validity blob for newly created chunk %s.%s.%lld",
          p->schemaName, p->shadowChunksName, *chunk_rowid);
      goto cleanup;
    }
    validitySize = sqlite3_blob_bytes(*blobChunksValidity);
    if (validitySize != p->chunk_size / CHAR_BIT) {
      vtab_set_error(&p->base,
                     VEC_INTERAL_ERROR
                     "validity blob size mismatch for newly created chunk "
                     "%s.%s.%lld. Exepcted %lld, got %lld",
                     p->schemaName, p->shadowChunksName, *chunk_rowid,
                     p->chunk_size / CHAR_BIT, validitySize);
      goto cleanup;
    }
    *bufferChunksValidity = sqlite3_malloc(validitySize);
    rc = sqlite3_blob_read(*blobChunksValidity, (void *)*bufferChunksValidity,
                           validitySize, 0);
    if (rc != SQLITE_OK) {
      vtab_set_error(&p->base,
                     VEC_INTERAL_ERROR
                     "could not read validity blob newly created chunk "
                     "%s.%s.%lld",
                     p->schemaName, p->shadowChunksName, *chunk_rowid);
      goto cleanup;
    }
  }

  rc = SQLITE_OK;

cleanup:
  return rc;
}

#define VEC0_FLAT_WRITE_BYTES (64 * 1024)

struct Vec0FlatWrite {
  i64 chunk;
  int offset, n, capacity;
  unsigned char data[];
};

static void vec0_flat_clear(vec0_vtab *p) {
  p->flatWriteGeneration++;
  for (int i = 0; i < VEC0_MAX_VECTOR_COLUMNS; i++) {
    sqlite3_free(p->flatWrites[i]);
    p->flatWrites[i] = NULL;
  }
}

static int vec0_flat_open(vec0_vtab *p, int col, i64 chunk, int write, sqlite3_blob **blob) {
  int rc = sqlite3_blob_open(p->db, p->schemaName, p->shadowVectorChunksNames[col],
                             "vectors", chunk, write, blob);
  if (rc != SQLITE_OK) {
    vtab_set_error(&p->base, "Error opening vector blob at %s.%s.%lld",
                   p->schemaName, p->shadowVectorChunksNames[col], chunk);
    return rc;
  }
  i64 expected = p->chunk_size * vector_column_byte_size(p->vector_columns[col]);
  i64 actual = sqlite3_blob_bytes(*blob);
  if (actual != expected) {
    // IMP: V16386_00456
    vtab_set_error(&p->base, VEC_INTERAL_ERROR
        "vector blob size mismatch on %s.%s.%lld. Expected %lld, actual %lld",
        p->schemaName, p->shadowVectorChunksNames[col], chunk, expected, actual);
    sqlite3_blob_close(*blob);
    *blob = NULL;
    return SQLITE_ERROR;
  }
  return SQLITE_OK;
}

static int vec0_flat_flush_column(vec0_vtab *p, int col) {
  struct Vec0FlatWrite *w = p->flatWrites[col];
  if (!w) return SQLITE_OK;
  // SQLite can call rollback while opening/writing the blob; keep ownership here.
  p->flatWrites[col] = NULL;
  unsigned generation = p->flatWriteGeneration;
  p->flatFlushing++;
  sqlite3_blob *blob = NULL;
  int rc = vec0_flat_open(p, col, w->chunk, 1, &blob);
  if (rc == SQLITE_OK) rc = sqlite3_blob_write(blob, w->data, w->n, w->offset);
  int brc = sqlite3_blob_close(blob);
  if (rc == SQLITE_OK) rc = brc;
  p->flatFlushing--;
  if (rc == SQLITE_OK || generation != p->flatWriteGeneration) sqlite3_free(w);
  else p->flatWrites[col] = w;
  return rc;
}

static int vec0_flat_flush(vec0_vtab *p) {
  for (int col = 0; col < p->numVectorColumns; col++) {
    int rc = vec0_flat_flush_column(p, col);
    if (rc != SQLITE_OK) return rc;
  }
  return SQLITE_OK;
}

static int vec0_flat_write(vec0_vtab *p, int col, i64 chunk, i64 slot, const void *data) {
  int bytes = vector_column_byte_size(p->vector_columns[col]);
  if (slot < 0 || slot >= p->chunk_size) return SQLITE_CORRUPT;
  i64 offset = slot * bytes;
  if (offset > INT_MAX - bytes) return SQLITE_CORRUPT;
  struct Vec0FlatWrite *w = p->flatWrites[col];
  if (w && (w->chunk != chunk || w->offset + w->n != offset || w->n + bytes > w->capacity)) {
    int rc = vec0_flat_flush_column(p, col);
    if (rc != SQLITE_OK) return rc;
    w = NULL;
  }
  if (!w) {
    sqlite3_blob *blob = NULL;
    int rc = vec0_flat_open(p, col, chunk, 0, &blob);
    int brc = sqlite3_blob_close(blob);
    if (rc != SQLITE_OK) return rc;
    if (brc != SQLITE_OK) return brc;
    int capacity = VEC0_FLAT_WRITE_BYTES;
    i64 remaining = (p->chunk_size - slot) * bytes;
    if (remaining < capacity) capacity = remaining;
    w = sqlite3_malloc64(sizeof(*w) + (sqlite3_uint64)capacity);
    if (!w) return SQLITE_NOMEM;
    w->chunk = chunk; w->offset = offset; w->n = 0; w->capacity = capacity;
    p->flatWrites[col] = w;
  }
  memcpy(w->data + w->n, data, bytes);
  w->n += bytes;
  return SQLITE_OK;
}

/**
 * @brief
 *
 * @param p vec0 virtual table
 * @param chunk_rowid: which chunk to write to
 * @param chunk_offset: the offset inside the chunk to write the vector to.
 * @param rowid: the rowid of the inserting row
 * @param vectorDatas: array of the vector data to insert
 * @param blobValidity: writeable validity blob of the row's assigned chunk.
 * @param validity: snapshot buffer of the valdity column from the row's
 * assigned chunk.
 * @return int SQLITE_OK on success, error code on failure
 */
int vec0Update_InsertWriteFinalStep(vec0_vtab *p, i64 chunk_rowid,
                                    i64 chunk_offset, i64 rowid,
                                    void *vectorDatas[],
                                    sqlite3_blob *blobChunksValidity,
                                    const unsigned char *bufferChunksValidity) {
  int rc, brc;
  sqlite3_blob *blobChunksRowids = NULL;

  // mark the validity bit for this row in the chunk's validity bitmap
  // Get the byte offset of the bitmap
  char unsigned bx = bufferChunksValidity[chunk_offset / CHAR_BIT];
  // set the bit at the chunk_offset position inside that byte
  bx = bx | (1 << (chunk_offset % CHAR_BIT));
  // write that 1 byte
  rc = sqlite3_blob_write(blobChunksValidity, &bx, 1, chunk_offset / CHAR_BIT);
  if (rc != SQLITE_OK) {
    vtab_set_error(&p->base, VEC_INTERAL_ERROR "could not mark validity bit ");
    return rc;
  }

  // Go insert the vector data into the vector chunk shadow tables
  for (int i = 0; i < p->numVectorColumns; i++) {
    // Non-FLAT columns (rescore, IVF, DiskANN) don't use _vector_chunks
    if (!vec0_column_in_chunks(p, i))
      continue;

    rc = vec0_flat_write(p, i, chunk_rowid, chunk_offset, vectorDatas[i]);
    if (rc != SQLITE_OK) goto cleanup;
  }

  // write the new rowid to the rowids column of the _chunks table
  rc = sqlite3_blob_open(p->db, p->schemaName, p->shadowChunksName, "rowids",
                         chunk_rowid, 1, &blobChunksRowids);
  if (rc != SQLITE_OK) {
    // IMP: V09221_26060
    vtab_set_error(&p->base,
                   VEC_INTERAL_ERROR "could not open rowids blob on %s.%s.%lld",
                   p->schemaName, p->shadowChunksName, chunk_rowid);
    goto cleanup;
  }
  i64 expected = p->chunk_size * sizeof(i64);
  i64 actual = sqlite3_blob_bytes(blobChunksRowids);
  if (expected != actual) {
    // IMP: V12779_29618
    vtab_set_error(
        &p->base,
        VEC_INTERAL_ERROR
        "rowids blob size mismatch on %s.%s.%lld. Expected %lld, actual %lld",
        p->schemaName, p->shadowChunksName, chunk_rowid, expected, actual);
    rc = SQLITE_ERROR;
    goto cleanup;
  }
  rc = sqlite3_blob_write(blobChunksRowids, &rowid, sizeof(i64),
                          chunk_offset * sizeof(i64));
  if (rc != SQLITE_OK) {
    vtab_set_error(
        &p->base, VEC_INTERAL_ERROR "could not write rowids blob on %s.%s.%lld",
        p->schemaName, p->shadowChunksName, chunk_rowid);
    rc = SQLITE_ERROR;
    goto cleanup;
  }

  // Now with all the vectors inserted, go back and update the _rowids table
  // with the new chunk_rowid/chunk_offset values
  rc = vec0_rowids_update_position(p, rowid, chunk_rowid, chunk_offset);

cleanup:
  brc = sqlite3_blob_close(blobChunksRowids);
  if ((rc == SQLITE_OK) && (brc != SQLITE_OK)) {
    vtab_set_error(
        &p->base, VEC_INTERAL_ERROR "could not close rowids blob on %s.%s.%lld",
        p->schemaName, p->shadowChunksName, chunk_rowid);
    return brc;
  }
  return rc;
}

static int vec0_validate_metadata_value(vec0_vtab *p, int metadata_column_idx,
                                        sqlite3_value *v) {
  const struct Vec0MetadataColumnDefinition *metadata_column =
      &p->metadata_columns[metadata_column_idx];
  switch(metadata_column->kind) {
    case VEC0_METADATA_COLUMN_KIND_BOOLEAN: {
      if(sqlite3_value_type(v) != SQLITE_INTEGER || ((sqlite3_value_int(v) != 0) && (sqlite3_value_int(v) != 1))) {
        vtab_set_error(&p->base, "Expected 0 or 1 for BOOLEAN metadata column %.*s", metadata_column->name_length, metadata_column->name);
        return SQLITE_ERROR;
      }
      break;
    }
    case VEC0_METADATA_COLUMN_KIND_INTEGER: {
      if(sqlite3_value_type(v) != SQLITE_INTEGER) {
        vtab_set_error(&p->base, "Expected integer for INTEGER metadata column %.*s, received %s", metadata_column->name_length, metadata_column->name, type_name(sqlite3_value_type(v)));
        return SQLITE_ERROR;
      }
      break;
    }
    case VEC0_METADATA_COLUMN_KIND_FLOAT: {
      if(sqlite3_value_type(v) != SQLITE_FLOAT) {
        vtab_set_error(&p->base, "Expected float for FLOAT metadata column %.*s, received %s", metadata_column->name_length, metadata_column->name, type_name(sqlite3_value_type(v)));
        return SQLITE_ERROR;
      }
      break;
    }
    case VEC0_METADATA_COLUMN_KIND_TEXT: {
      if(sqlite3_value_type(v) != SQLITE_TEXT) {
        vtab_set_error(&p->base, "Expected text for TEXT metadata column %.*s, received %s", metadata_column->name_length, metadata_column->name, type_name(sqlite3_value_type(v)));
        return SQLITE_ERROR;
      }
      break;
    }
  }
  return SQLITE_OK;
}

int vec0_write_metadata_value(vec0_vtab *p, int metadata_column_idx, i64 rowid, i64 chunk_id, i64 chunk_offset, sqlite3_value * v, int isupdate) {
  int rc;
  vec0_metadata_column_kind kind = p->metadata_columns[metadata_column_idx].kind;

  sqlite3_blob * blobValue = NULL;
  rc = sqlite3_blob_open(p->db, p->schemaName, p->shadowMetadataChunksNames[metadata_column_idx], "data", chunk_id, 1, &blobValue);
  if(rc != SQLITE_OK) {
    goto done;
  }

  switch(kind) {
    case VEC0_METADATA_COLUMN_KIND_BOOLEAN: {
      u8 block;
      int value = sqlite3_value_int(v);
      rc = sqlite3_blob_read(blobValue, &block, sizeof(u8), (int) (chunk_offset / CHAR_BIT));
      if(rc != SQLITE_OK) {
        goto done;
      }

      if (value) {
        block |= 1 << (chunk_offset % CHAR_BIT);
      } else {
        block &= ~(1 << (chunk_offset % CHAR_BIT));
      }

      rc = sqlite3_blob_write(blobValue, &block, sizeof(u8), chunk_offset / CHAR_BIT);
      break;
    }
    case VEC0_METADATA_COLUMN_KIND_INTEGER: {
      i64 value = sqlite3_value_int64(v);
      rc = sqlite3_blob_write(blobValue, &value, sizeof(value), chunk_offset * sizeof(i64));
      break;
    }
    case VEC0_METADATA_COLUMN_KIND_FLOAT: {
      double value = sqlite3_value_double(v);
      rc = sqlite3_blob_write(blobValue, &value, sizeof(value), chunk_offset * sizeof(double));
      break;
    }
    case VEC0_METADATA_COLUMN_KIND_TEXT: {
      int prev_n;
      rc = sqlite3_blob_read(blobValue, &prev_n, sizeof(int), chunk_offset * VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH);
      if(rc != SQLITE_OK) {
        goto done;
      }

      const char * s = (const char *) sqlite3_value_text(v);
      int n = sqlite3_value_bytes(v);
      u8 view[VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH];
      memset(view, 0, VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH);
      memcpy(view, &n, sizeof(int));
      memcpy(view+4, s, min(n, VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH-4));

      rc = sqlite3_blob_write(blobValue, &view, VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH, chunk_offset * VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH);
      if(n > VEC0_METADATA_TEXT_VIEW_DATA_LENGTH) {
        const char * zSql;

        if(isupdate && (prev_n > VEC0_METADATA_TEXT_VIEW_DATA_LENGTH)) {
          zSql = sqlite3_mprintf("UPDATE " VEC0_SHADOW_METADATA_TEXT_DATA_NAME " SET data = ?2 WHERE rowid = ?1", p->schemaName, p->tableName, metadata_column_idx);
        }else {
          zSql = sqlite3_mprintf("INSERT INTO " VEC0_SHADOW_METADATA_TEXT_DATA_NAME " (rowid, data) VALUES (?1, ?2)", p->schemaName, p->tableName, metadata_column_idx);
        }
        if(!zSql) {
          rc = SQLITE_NOMEM;
          goto done;
        }
        sqlite3_stmt * stmt;
        rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, NULL);
        if(rc != SQLITE_OK) {
          goto done;
        }
        sqlite3_bind_int64(stmt, 1, rowid);
        sqlite3_bind_text(stmt, 2, s, n, SQLITE_STATIC);
        rc = sqlite3_step(stmt);
        sqlite3_finalize(stmt);

        if(rc != SQLITE_DONE) {
          rc = SQLITE_ERROR;
          goto done;
        }
      }
      else if(prev_n > VEC0_METADATA_TEXT_VIEW_DATA_LENGTH) {
        const char * zSql = sqlite3_mprintf("DELETE FROM " VEC0_SHADOW_METADATA_TEXT_DATA_NAME " WHERE rowid = ?", p->schemaName, p->tableName, metadata_column_idx);
        if(!zSql) {
          rc = SQLITE_NOMEM;
          goto done;
        }
        sqlite3_stmt * stmt;
        rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, NULL);
        if(rc != SQLITE_OK) {
          goto done;
        }
        sqlite3_bind_int64(stmt, 1, rowid);
        rc = sqlite3_step(stmt);
        sqlite3_finalize(stmt);

        if(rc != SQLITE_DONE) {
          rc = SQLITE_ERROR;
          goto done;
        }
      }
      break;
    }
  }

  if(rc != SQLITE_OK) {

  }
  rc = sqlite3_blob_close(blobValue);
  if(rc != SQLITE_OK) {
    goto done;
  }

  if (p->zoneMaps) {
    rc = vec0_zonemap_widen(p, metadata_column_idx, chunk_id, v);
  }

  done:
    return rc;
}


/**
 * @brief Handles INSERT INTO operations on a vec0 table.
 *
 * @return int SQLITE_OK on success, otherwise error code on failure
 */
// Forward declaration: needed for INSERT OR REPLACE handling in vec0Update_Insert
int vec0Update_Delete(sqlite3_vtab *pVTab, sqlite3_value *idValue);

int vec0Update_Insert(sqlite3_vtab *pVTab, int argc, sqlite3_value **argv,
                      sqlite_int64 *pRowid) {
  UNUSED_PARAMETER(argc);
  vec0_vtab *p = (vec0_vtab *)pVTab;
  int rc;
  // Rowid for the inserted row, deterimined by the inserted ID + _rowids shadow
  // table
  i64 rowid;

  // Array to hold the vector data of the inserted row. Individual elements will
  // have a lifetime bound to the argv[..] values.
  void *vectorDatas[VEC0_MAX_VECTOR_COLUMNS];
  // Array to hold cleanup functions for vectorDatas[]
  vector_cleanup cleanups[VEC0_MAX_VECTOR_COLUMNS];

  sqlite3_value * partitionKeyValues[VEC0_MAX_PARTITION_COLUMNS];

  // Rowid of the chunk in the _chunks shadow table that the row will be a part
  // of.
  i64 chunk_rowid;
  // offset within the chunk where the rowid belongs
  i64 chunk_offset;

  // a write-able blob of the validity column for the given chunk. Used to mark
  // validity bit
  sqlite3_blob *blobChunksValidity = NULL;
  // buffer for the valididty column for the given chunk. Maybe not needed here?
  const unsigned char *bufferChunksValidity = NULL;
  int numReadVectors = 0;

  // Read all provided partition key values into partitionKeyValues
  for (int i = 0; i < vec0_num_defined_user_columns(p); i++) {
    if(p->user_column_kinds[i] != SQLITE_VEC0_USER_COLUMN_KIND_PARTITION) {
      continue;
    }
    int partition_key_idx = p->user_column_idxs[i];
    partitionKeyValues[partition_key_idx] = argv[2+VEC0_COLUMN_USERN_START + i];

    int new_value_type = sqlite3_value_type(partitionKeyValues[partition_key_idx]);
    if((new_value_type != SQLITE_NULL) && (new_value_type != p->paritition_columns[partition_key_idx].type)) {
      // IMP: V11454_28292
      vtab_set_error(
        pVTab,
        "Parition key type mismatch: The partition key column %.*s has type %s, but %s was provided.",
        p->paritition_columns[partition_key_idx].name_length,
        p->paritition_columns[partition_key_idx].name,
        type_name(p->paritition_columns[partition_key_idx].type),
        type_name(new_value_type)
      );
      rc = SQLITE_ERROR;
      goto cleanup;
    }
  }

  // read all the inserted vectors  into vectorDatas, validate their lengths.
  for (int i = 0; i < vec0_num_defined_user_columns(p); i++) {
    if(p->user_column_kinds[i] != SQLITE_VEC0_USER_COLUMN_KIND_VECTOR) {
      continue;
    }
    int vector_column_idx = p->user_column_idxs[i];
    sqlite3_value *valueVector = argv[2 + VEC0_COLUMN_USERN_START + i];
    size_t dimensions;

    char *pzError;
    enum VectorElementType elementType;
    rc = vector_from_value(valueVector, &vectorDatas[vector_column_idx], &dimensions,
                           &elementType, &cleanups[vector_column_idx], &pzError);
    if (rc != SQLITE_OK) {
      // IMP: V06519_23358
      vtab_set_error(
          pVTab, "Inserted vector for the \"%.*s\" column is invalid: %z",
          p->vector_columns[vector_column_idx].name_length, p->vector_columns[vector_column_idx].name, pzError);
      rc = SQLITE_ERROR;
      goto cleanup;
    }

    numReadVectors++;
    if (elementType != p->vector_columns[vector_column_idx].element_type) {
      // IMP: V08221_25059
      vtab_set_error(
          pVTab,
          "Inserted vector for the \"%.*s\" column is expected to be of type "
          "%s, but a %s vector was provided.",
          p->vector_columns[i].name_length, p->vector_columns[i].name,
          vector_subtype_name(p->vector_columns[i].element_type),
          vector_subtype_name(elementType));
      rc = SQLITE_ERROR;
      goto cleanup;
    }

    if (dimensions != p->vector_columns[vector_column_idx].dimensions) {
      // IMP: V01145_17984
      vtab_set_error(
          pVTab,
          "Dimension mismatch for inserted vector for the \"%.*s\" column. "
          "Expected %d dimensions but received %d.",
          p->vector_columns[vector_column_idx].name_length, p->vector_columns[vector_column_idx].name,
          p->vector_columns[vector_column_idx].dimensions, dimensions);
      rc = SQLITE_ERROR;
      goto cleanup;
    }
  }

  // Cannot insert a value in the hidden "distance" column
  if (sqlite3_value_type(argv[2 + vec0_column_distance_idx(p)]) !=
      SQLITE_NULL) {
    // IMP: V24228_08298
    vtab_set_error(pVTab,
                   "A value was provided for the hidden \"distance\" column.");
    rc = SQLITE_ERROR;
    goto cleanup;
  }
  // Cannot insert a value in the hidden "k" column
  if (sqlite3_value_type(argv[2 + vec0_column_k_idx(p)]) != SQLITE_NULL) {
    // IMP: V11875_28713
    vtab_set_error(pVTab, "A value was provided for the hidden \"k\" column.");
    rc = SQLITE_ERROR;
    goto cleanup;
  }
  // Cannot insert a value in the hidden "mmr_lambda" column
  if (sqlite3_value_type(argv[2 + vec0_column_mmr_lambda_idx(p)]) != SQLITE_NULL) {
    vtab_set_error(pVTab, "A value was provided for the hidden \"mmr_lambda\" column.");
    rc = SQLITE_ERROR;
    goto cleanup;
  }

  // A rejected INSERT must leave both new rowids and REPLACE targets intact.
  sqlite3_value *auxValues[VEC0_MAX_AUXILIARY_COLUMNS];
  if (p->numAuxiliaryColumns > 0) {
    for (int i = 0; i < vec0_num_defined_user_columns(p); i++) {
      if (p->user_column_kinds[i] != SQLITE_VEC0_USER_COLUMN_KIND_AUXILIARY) {
        continue;
      }
      int auxiliary_key_idx = p->user_column_idxs[i];
      sqlite3_value *v = argv[2 + VEC0_COLUMN_USERN_START + i];
      int v_type = sqlite3_value_type(v);
      if (v_type != SQLITE_NULL && v_type != p->auxiliary_columns[auxiliary_key_idx].type) {
        rc = SQLITE_CONSTRAINT;
        vtab_set_error(
          pVTab,
          "Auxiliary column type mismatch: The auxiliary column %.*s has type %s, but %s was provided.",
          p->auxiliary_columns[auxiliary_key_idx].name_length,
          p->auxiliary_columns[auxiliary_key_idx].name,
          type_name(p->auxiliary_columns[auxiliary_key_idx].type),
          type_name(v_type)
        );
        goto cleanup;
      }
      auxValues[auxiliary_key_idx] = v;
    }
  }
  if (p->numMetadataColumns > 0) {
    for (int i = 0; i < vec0_num_defined_user_columns(p); i++) {
      if (p->user_column_kinds[i] != SQLITE_VEC0_USER_COLUMN_KIND_METADATA) {
        continue;
      }
      rc = vec0_validate_metadata_value(p, p->user_column_idxs[i],
                                       argv[2 + VEC0_COLUMN_USERN_START + i]);
      if (rc != SQLITE_OK) {
        goto cleanup;
      }
    }
  }

  // Handle INSERT OR REPLACE: if the conflict resolution is REPLACE and the
  // row already exists, delete the existing row first before inserting.
  if (sqlite3_vtab_on_conflict(p->db) == SQLITE_REPLACE) {
    sqlite3_value *idValue = argv[2 + VEC0_COLUMN_ID];
    int idType = sqlite3_value_type(idValue);
    int existingRowExists = 0;

    if (p->pkIsText && idType == SQLITE_TEXT) {
      i64 existingRowid;
      rc = vec0_rowid_from_id(p, idValue, &existingRowid);
      if (rc == SQLITE_OK) {
        existingRowExists = 1;
      } else if (rc == SQLITE_EMPTY) {
        rc = SQLITE_OK; // row doesn't exist, proceed with normal insert
      } else {
        goto cleanup;
      }
    } else if (!p->pkIsText && idType == SQLITE_INTEGER) {
      i64 existingRowid = sqlite3_value_int64(idValue);
      i64 chunk_id_tmp, chunk_offset_tmp;
      rc = vec0_get_chunk_position(p, existingRowid, NULL, &chunk_id_tmp, &chunk_offset_tmp);
      if (rc == SQLITE_OK) {
        existingRowExists = 1;
      } else if (rc == SQLITE_EMPTY) {
        rc = SQLITE_OK; // row doesn't exist, proceed with normal insert
      } else {
        goto cleanup;
      }
    }

    if (existingRowExists) {
      rc = vec0Update_Delete(pVTab, idValue);
      if (rc != SQLITE_OK) {
        goto cleanup;
      }
    }
  }

  // Step #1: Insert/get a rowid for this row, from the _rowids table.
  rc = vec0Update_InsertRowidStep(p, argv[2 + VEC0_COLUMN_ID], &rowid);
  if (rc != SQLITE_OK) {
    goto cleanup;
  }

  if (!vec0_all_columns_diskann(p)) {
    // Step #2: Find the next "available" position in the _chunks table for this
    // row.
    rc = vec0Update_InsertNextAvailableStep(p, partitionKeyValues,
    &chunk_rowid, &chunk_offset,
                                            &blobChunksValidity,
                                            &bufferChunksValidity);
    if (rc != SQLITE_OK) {
      goto cleanup;
    }

    // Step #3: With the next available chunk position, write out all the vectors
    //          to their specified location.
    rc = vec0Update_InsertWriteFinalStep(p, chunk_rowid, chunk_offset, rowid,
                                         vectorDatas, blobChunksValidity,
                                         bufferChunksValidity);
    if (rc != SQLITE_OK) {
      goto cleanup;
    }
  }

#if SQLITE_VEC_ENABLE_DISKANN
  // Step #4: Insert into DiskANN graph for indexed vector columns
  for (int i = 0; i < p->numVectorColumns; i++) {
    if (p->vector_columns[i].index_type != VEC0_INDEX_TYPE_DISKANN) continue;
    rc = diskann_insert(p, i, rowid, vectorDatas[i]);
    if (rc != SQLITE_OK) {
      goto cleanup;
    }
  }
#endif

#if SQLITE_VEC_ENABLE_RESCORE
  rc = rescore_on_insert(p, chunk_rowid, chunk_offset, rowid, vectorDatas);
  if (rc != SQLITE_OK) {
    goto cleanup;
  }
#endif

#if SQLITE_VEC_ENABLE_HNSW
  for (int i = 0; i < p->numVectorColumns; i++) {
    if (p->vector_columns[i].index_type != VEC0_INDEX_TYPE_HNSW) continue;
    rc = hnsw_insert(p, i, rowid, vectorDatas[i]);
    if (rc != SQLITE_OK) {
      goto cleanup;
    }
  }
#endif

#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  // Step #4: IVF index insert (if any vector column uses IVF)
  for (int i = 0; i < p->numVectorColumns; i++) {
    if (p->vector_columns[i].index_type != VEC0_INDEX_TYPE_IVF) continue;
    int vecSize = (int)vector_column_byte_size(p->vector_columns[i]);
    rc = ivf_insert(p, i, rowid, vectorDatas[i], vecSize);
    if (rc != SQLITE_OK) {
      goto cleanup;
    }
  }
#endif

  if(p->numAuxiliaryColumns > 0) {
    if (!p->storage) {
      sqlite3_stmt *stmt;
      sqlite3_str * s = sqlite3_str_new(NULL);
      sqlite3_str_appendf(s, "INSERT INTO " VEC0_SHADOW_AUXILIARY_NAME "(rowid ", p->schemaName, p->tableName);
      for(int i = 0; i < p->numAuxiliaryColumns; i++) {
        sqlite3_str_appendf(s, ", value%02d", i);
      }
      sqlite3_str_appendall(s, ") VALUES (? ");
      for(int i = 0; i < p->numAuxiliaryColumns; i++) {
        sqlite3_str_appendall(s, ", ?");
      }
      sqlite3_str_appendall(s, ")");
      char * zSql = sqlite3_str_finish(s);
      if(!zSql) {
        rc = SQLITE_NOMEM;
        goto cleanup;
      }
      rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, NULL);
      sqlite3_free(zSql);
      if(rc != SQLITE_OK) {
        goto cleanup;
      }
      sqlite3_bind_int64(stmt, 1, rowid);
      for (int i = 0; i < p->numAuxiliaryColumns; i++) {
        // 1-based binds, after the rowid parameter
        sqlite3_bind_value(stmt, 1 + 1 + i, auxValues[i]);
      }
      rc = sqlite3_step(stmt);
      sqlite3_finalize(stmt);
      if(rc != SQLITE_DONE) {
        rc = SQLITE_ERROR;
        goto cleanup;
      }
    }
  }
  if (p->storage) {
    rc = vec0_storage_error(p, p->storage->xPut(p->storageHandle, rowid, auxValues,
                                                (const void *const *)vectorDatas));
    if (rc != SQLITE_OK) goto cleanup;
  }


  for(int i = 0; i < vec0_num_defined_user_columns(p); i++) {
    if(p->user_column_kinds[i] != SQLITE_VEC0_USER_COLUMN_KIND_METADATA) {
      continue;
    }
    int metadata_idx = p->user_column_idxs[i];
    sqlite3_value *v = argv[2 + VEC0_COLUMN_USERN_START + i];
    rc = vec0_write_metadata_value(p, metadata_idx, rowid, chunk_rowid, chunk_offset, v, 0);
    if(rc != SQLITE_OK) {
      goto cleanup;
    }
  }

  *pRowid = rowid;
  rc = SQLITE_OK;

cleanup:
  for (int i = 0; i < numReadVectors; i++) {
    cleanups[i](vectorDatas[i]);
  }
  sqlite3_free((void *)bufferChunksValidity);
  int brc = sqlite3_blob_close(blobChunksValidity);
  if ((rc == SQLITE_OK) && (brc != SQLITE_OK)) {
    vtab_set_error(&p->base,
                   VEC_INTERAL_ERROR "unknown error, blobChunksValidity could "
                                     "not be closed, please file an issue");
    return brc;
  }
  return rc;
}

// Clears the row's validity bit, and sets *chunkEmpty to whether that was the
// chunk's last set bit.
int vec0Update_Delete_ClearValidity(vec0_vtab *p, i64 chunk_id,
                                    u64 chunk_offset, int *chunkEmpty) {
  int rc, brc;
  sqlite3_blob *blobChunksValidity = NULL;
  char unsigned bx;
  int validityOffset = chunk_offset / CHAR_BIT;

  // 2. ensure chunks.validity bit is 1, then set to 0
  rc = sqlite3_blob_open(p->db, p->schemaName, p->shadowChunksName, "validity",
                         chunk_id, 1, &blobChunksValidity);
  if (rc != SQLITE_OK) {
    // IMP: V26002_10073
    vtab_set_error(&p->base, "could not open validity blob for %s.%s.%lld",
                   p->schemaName, p->shadowChunksName, chunk_id);
    return SQLITE_ERROR;
  }
  // will skip the sqlite3_blob_bytes(blobChunksValidity) check for now,
  // the read below would catch it

  rc = sqlite3_blob_read(blobChunksValidity, &bx, sizeof(bx), validityOffset);
  if (rc != SQLITE_OK) {
    // IMP: V21193_05263
    vtab_set_error(
        &p->base, "could not read validity blob for %s.%s.%lld at %d",
        p->schemaName, p->shadowChunksName, chunk_id, validityOffset);
    goto cleanup;
  }
  if (!((bx >> (chunk_offset % CHAR_BIT)) & 1)) {
    // IMP: V21193_05263
    rc = SQLITE_ERROR;
    vtab_set_error(
        &p->base,
        "vec0 deletion error: validity bit is not set for %s.%s.%lld at %d",
        p->schemaName, p->shadowChunksName, chunk_id, validityOffset);
    goto cleanup;
  }
  char unsigned mask = ~(1 << (chunk_offset % CHAR_BIT));
  char result = bx & mask;
  rc = sqlite3_blob_write(blobChunksValidity, &result, sizeof(bx),
                          validityOffset);
  if (rc != SQLITE_OK) {
    vtab_set_error(
        &p->base, "could not write to validity blob for %s.%s.%lld at %d",
        p->schemaName, p->shadowChunksName, chunk_id, validityOffset);
    goto cleanup;
  }

  // Another set bit in this byte keeps the chunk, as it does for most deletes,
  // so the rest of the bitmap is read only once this byte is zero.
  *chunkEmpty = 0;
  if (result == 0) {
    int validitySize = sqlite3_blob_bytes(blobChunksValidity);
    unsigned char *validity = sqlite3_malloc(validitySize);
    if (!validity) {
      rc = SQLITE_NOMEM;
      goto cleanup;
    }
    rc = sqlite3_blob_read(blobChunksValidity, validity, validitySize, 0);
    if (rc == SQLITE_OK) {
      *chunkEmpty = 1;
      for (int i = 0; i < validitySize; i++) {
        if (validity[i] != 0) {
          *chunkEmpty = 0;
          break;
        }
      }
    } else {
      vtab_set_error(&p->base, "could not read validity blob for %s.%s.%lld",
                     p->schemaName, p->shadowChunksName, chunk_id);
    }
    sqlite3_free(validity);
  }

cleanup:

  brc = sqlite3_blob_close(blobChunksValidity);
  if (rc != SQLITE_OK)
    return rc;
  if (brc != SQLITE_OK) {
    vtab_set_error(&p->base,
                   "vec0 deletion error: Error commiting validity blob "
                   "transaction on %s.%s.%lld at %d",
                   p->schemaName, p->shadowChunksName, chunk_id,
                   validityOffset);
    return brc;
  }
  return SQLITE_OK;
}

int vec0Update_Delete_ClearRowid(vec0_vtab *p, i64 chunk_id,
                                  u64 chunk_offset) {
  int rc, brc;
  sqlite3_blob *blobChunksRowids = NULL;
  i64 zero = 0;

  rc = sqlite3_blob_open(p->db, p->schemaName, p->shadowChunksName, "rowids",
                         chunk_id, 1, &blobChunksRowids);
  if (rc != SQLITE_OK) {
    vtab_set_error(&p->base, "could not open rowids blob for %s.%s.%lld",
                   p->schemaName, p->shadowChunksName, chunk_id);
    return SQLITE_ERROR;
  }

  rc = sqlite3_blob_write(blobChunksRowids, &zero, sizeof(zero),
                          chunk_offset * sizeof(i64));
  if (rc != SQLITE_OK) {
    vtab_set_error(&p->base,
                   "could not write to rowids blob for %s.%s.%lld at %llu",
                   p->schemaName, p->shadowChunksName, chunk_id, chunk_offset);
  }

  brc = sqlite3_blob_close(blobChunksRowids);
  if (rc != SQLITE_OK)
    return rc;
  if (brc != SQLITE_OK) {
    vtab_set_error(&p->base,
                   "vec0 deletion error: Error commiting rowids blob "
                   "transaction on %s.%s.%lld at %llu",
                   p->schemaName, p->shadowChunksName, chunk_id, chunk_offset);
    return brc;
  }
  return SQLITE_OK;
}

int vec0Update_Delete_ClearVectors(vec0_vtab *p, i64 chunk_id,
                                    u64 chunk_offset) {
  int rc, brc;
  for (int i = 0; i < p->numVectorColumns; i++) {
    // Non-FLAT columns (rescore, IVF, DiskANN) don't use _vector_chunks
    if (!vec0_column_in_chunks(p, i))
      continue;
    sqlite3_blob *blobVectors = NULL;
    size_t n = vector_column_byte_size(p->vector_columns[i]);

    rc = sqlite3_blob_open(p->db, p->schemaName,
                           p->shadowVectorChunksNames[i], "vectors",
                           chunk_id, 1, &blobVectors);
    if (rc != SQLITE_OK) {
      vtab_set_error(&p->base,
                     "could not open vector blob for %s.%s.%lld column %d",
                     p->schemaName, p->shadowVectorChunksNames[i], chunk_id, i);
      return SQLITE_ERROR;
    }

    void *zeroBuf = sqlite3_malloc(n);
    if (!zeroBuf) {
      sqlite3_blob_close(blobVectors);
      return SQLITE_NOMEM;
    }
    memset(zeroBuf, 0, n);

    rc = sqlite3_blob_write(blobVectors, zeroBuf, n, chunk_offset * n);
    sqlite3_free(zeroBuf);
    if (rc != SQLITE_OK) {
      vtab_set_error(
          &p->base,
          "could not write to vector blob for %s.%s.%lld at %llu column %d",
          p->schemaName, p->shadowVectorChunksNames[i], chunk_id,
          chunk_offset, i);
    }

    brc = sqlite3_blob_close(blobVectors);
    if (rc != SQLITE_OK)
      return rc;
    if (brc != SQLITE_OK) {
      vtab_set_error(&p->base,
                     "vec0 deletion error: Error commiting vector blob "
                     "transaction on %s.%s.%lld column %d",
                     p->schemaName, p->shadowVectorChunksNames[i], chunk_id, i);
      return brc;
    }
  }
  return SQLITE_OK;
}

// Deletes a chunk whose last row a DELETE cleared, with its rows in every
// chunk table.
int vec0Update_Delete_DeleteChunk(vec0_vtab *p, i64 chunk_id) {
  int rc;
  char *zSql;
  sqlite3_stmt *stmt;

  // Delete from _chunks
  zSql = sqlite3_mprintf(
      "DELETE FROM " VEC0_SHADOW_CHUNKS_NAME " WHERE rowid = ?",
      p->schemaName, p->tableName);
  if (!zSql)
    return SQLITE_NOMEM;
  rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, NULL);
  sqlite3_free(zSql);
  if (rc != SQLITE_OK)
    return rc;
  sqlite3_bind_int64(stmt, 1, chunk_id);
  rc = sqlite3_step(stmt);
  sqlite3_finalize(stmt);
  if (rc != SQLITE_DONE)
    return SQLITE_ERROR;

  // Delete from each _vector_chunksNN
  for (int i = 0; i < p->numVectorColumns; i++) {
    // Non-FLAT columns (rescore, IVF, DiskANN) don't use _vector_chunks
    if (!vec0_column_in_chunks(p, i))
      continue;
    zSql = sqlite3_mprintf(
        "DELETE FROM " VEC0_SHADOW_VECTOR_N_NAME " WHERE rowid = ?",
        p->schemaName, p->tableName, i);
    if (!zSql)
      return SQLITE_NOMEM;
    rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, NULL);
    sqlite3_free(zSql);
    if (rc != SQLITE_OK)
      return rc;
    sqlite3_bind_int64(stmt, 1, chunk_id);
    rc = sqlite3_step(stmt);
    sqlite3_finalize(stmt);
    if (rc != SQLITE_DONE)
      return SQLITE_ERROR;
  }

#if SQLITE_VEC_ENABLE_RESCORE
  rc = rescore_delete_chunk(p, chunk_id);
  if (rc != SQLITE_OK)
    return rc;
#endif

  // Delete from each _metadatachunksNN
  for (int i = 0; i < p->numMetadataColumns; i++) {
    zSql = sqlite3_mprintf(
        "DELETE FROM " VEC0_SHADOW_METADATA_N_NAME " WHERE rowid = ?",
        p->schemaName, p->tableName, i);
    if (!zSql)
      return SQLITE_NOMEM;
    rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, NULL);
    sqlite3_free(zSql);
    if (rc != SQLITE_OK)
      return rc;
    sqlite3_bind_int64(stmt, 1, chunk_id);
    rc = sqlite3_step(stmt);
    sqlite3_finalize(stmt);
    if (rc != SQLITE_DONE)
      return SQLITE_ERROR;
  }

  // Remove bounds before this chunk id can be reused.
  if (p->zoneMaps && p->numMetadataColumns) {
    zSql = sqlite3_mprintf("DELETE FROM " VEC0_SHADOW_INFO_NAME
                          " WHERE key=?1", p->schemaName, p->tableName);
    if (!zSql) return SQLITE_NOMEM;
    rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, NULL);
    sqlite3_free(zSql);
    if (rc != SQLITE_OK) return rc;
    for (int i = 0; i < p->numMetadataColumns; i++) {
      char key[64];
      sqlite3_snprintf(sizeof(key), key, "zonemap_%02d_%lld", i, chunk_id);
      rc = sqlite3_bind_text(stmt, 1, key, -1, SQLITE_STATIC);
      if (rc == SQLITE_OK) rc = sqlite3_step(stmt);
      sqlite3_reset(stmt);
      sqlite3_clear_bindings(stmt);
      if (rc != SQLITE_DONE) break;
    }
    sqlite3_finalize(stmt);
    if (rc != SQLITE_DONE) return rc;
  }

  // Invalidate cached stmtLatestChunk so it gets re-prepared on next insert.
  if (p->stmtLatestChunk) {
    sqlite3_finalize(p->stmtLatestChunk);
    p->stmtLatestChunk = NULL;
  }

  return SQLITE_OK;
}

int vec0Update_Delete_DeleteRowids(vec0_vtab *p, i64 rowid) {
  int rc;
  sqlite3_stmt *stmt = NULL;

  char *zSql =
      sqlite3_mprintf("DELETE FROM " VEC0_SHADOW_ROWIDS_NAME " WHERE rowid = ?",
                      p->schemaName, p->tableName);
  if (!zSql) {
    return SQLITE_NOMEM;
  }

  rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, NULL);
  sqlite3_free(zSql);
  if (rc != SQLITE_OK) {
    goto cleanup;
  }
  sqlite3_bind_int64(stmt, 1, rowid);
  rc = sqlite3_step(stmt);
  if (rc != SQLITE_DONE) {
    goto cleanup;
  }
  rc = SQLITE_OK;

cleanup:
  sqlite3_finalize(stmt);
  return rc;
}

int vec0Update_Delete_DeleteAux(vec0_vtab *p, i64 rowid) {
  int rc;
  sqlite3_stmt *stmt = NULL;
  if (p->storage) {
    return vec0_storage_error(p, p->storage->xDelete(p->storageHandle, rowid));
  }

  char *zSql =
      sqlite3_mprintf("DELETE FROM " VEC0_SHADOW_AUXILIARY_NAME " WHERE rowid = ?",
                      p->schemaName, p->tableName);
  if (!zSql) {
    return SQLITE_NOMEM;
  }

  rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, NULL);
  sqlite3_free(zSql);
  if (rc != SQLITE_OK) {
    goto cleanup;
  }
  sqlite3_bind_int64(stmt, 1, rowid);
  rc = sqlite3_step(stmt);
  if (rc != SQLITE_DONE) {
    goto cleanup;
  }
  rc = SQLITE_OK;

cleanup:
  sqlite3_finalize(stmt);
  return rc;
}

int vec0Update_Delete_ClearMetadata(vec0_vtab *p, int metadata_idx, i64 rowid, i64 chunk_id,
                                    u64 chunk_offset) {
  int rc;
  sqlite3_blob * blobValue;
  vec0_metadata_column_kind kind = p->metadata_columns[metadata_idx].kind;
  rc = sqlite3_blob_open(p->db, p->schemaName, p->shadowMetadataChunksNames[metadata_idx], "data", chunk_id, 1, &blobValue);
  if(rc != SQLITE_OK) {
    return rc;
  }

  switch(kind) {
    case VEC0_METADATA_COLUMN_KIND_BOOLEAN: {
      u8 block;
      rc = sqlite3_blob_read(blobValue, &block, sizeof(u8), (int) (chunk_offset / CHAR_BIT));
      if(rc != SQLITE_OK) {
        goto done;
      }

      block &= ~(1 << (chunk_offset % CHAR_BIT));
      rc = sqlite3_blob_write(blobValue, &block, sizeof(u8), chunk_offset / CHAR_BIT);
      break;
    }
    case VEC0_METADATA_COLUMN_KIND_INTEGER: {
      i64 v = 0;
      rc = sqlite3_blob_write(blobValue, &v, sizeof(v), chunk_offset * sizeof(i64));
      break;
    }
    case VEC0_METADATA_COLUMN_KIND_FLOAT: {
      double v = 0;
      rc = sqlite3_blob_write(blobValue, &v, sizeof(v), chunk_offset * sizeof(double));
      break;
    }
    case VEC0_METADATA_COLUMN_KIND_TEXT: {
      int n;
      rc = sqlite3_blob_read(blobValue, &n, sizeof(int), chunk_offset * VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH);
      if(rc != SQLITE_OK) {
        goto done;
      }

      u8 view[VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH];
      memset(view, 0, VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH);
      rc = sqlite3_blob_write(blobValue, &view, sizeof(view), chunk_offset * VEC0_METADATA_TEXT_VIEW_BUFFER_LENGTH);
      if(rc != SQLITE_OK) {
        goto done;
      }

      if(n > VEC0_METADATA_TEXT_VIEW_DATA_LENGTH) {
        const char * zSql = sqlite3_mprintf("DELETE FROM " VEC0_SHADOW_METADATA_TEXT_DATA_NAME " WHERE rowid = ?", p->schemaName, p->tableName, metadata_idx);
        if(!zSql) {
          rc = SQLITE_NOMEM;
          goto done;
        }
        sqlite3_stmt * stmt;
        rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, NULL);
        if(rc != SQLITE_OK) {
          goto done;
        }
        sqlite3_bind_int64(stmt, 1, rowid);
        rc = sqlite3_step(stmt);
        sqlite3_finalize(stmt);
        if(rc != SQLITE_DONE) {
          rc = SQLITE_ERROR;
          goto done;
        }
        // Fix for https://github.com/asg017/sqlite-vec/issues/274
        // sqlite3_step returns SQLITE_DONE (101) on DML success, but the
        // `done:` epilogue treats anything other than SQLITE_OK as an error.
        // Without this, SQLITE_DONE propagates up to vec0Update_Delete,
        // which aborts the DELETE scan and silently drops remaining rows.
        rc = SQLITE_OK;
      }
      break;
    }
  }
  int rc2;
  done:
  rc2 = sqlite3_blob_close(blobValue);
  if(rc == SQLITE_OK) {
    return rc2;
  }
  return rc;
}

int vec0Update_Delete(sqlite3_vtab *pVTab, sqlite3_value *idValue) {
  vec0_vtab *p = (vec0_vtab *)pVTab;
  int rc = vec0_flat_flush(p);
  if (rc != SQLITE_OK) return rc;
  i64 rowid;
  i64 chunk_id = 0;
  i64 chunk_offset = 0;
  int chunkEmpty = 0;

  if (p->pkIsText) {
    rc = vec0_rowid_from_id(p, idValue, &rowid);
    if (rc != SQLITE_OK) {
      return rc;
    }
  } else {
    rowid = sqlite3_value_int64(idValue);
  }

  // 1. Find chunk position for given rowid
  // 2. Ensure that validity bit for position is 1, then set to 0
  // 3. Zero out rowid in chunks.rowid
  // 4. Zero out vector data in all vector column chunks
  // 5. Delete value in _rowids table

#if SQLITE_VEC_ENABLE_DISKANN
  // DiskANN graph deletion for indexed columns
  for (int i = 0; i < p->numVectorColumns; i++) {
    if (p->vector_columns[i].index_type != VEC0_INDEX_TYPE_DISKANN) continue;
    rc = diskann_delete(p, i, rowid);
    if (rc != SQLITE_OK) {
      return rc;
    }
  }
#endif

  if (!vec0_all_columns_diskann(p)) {
    // 1. get chunk_id and chunk_offset from _rowids
    rc = vec0_get_chunk_position(p, rowid, NULL, &chunk_id, &chunk_offset);
    if (rc != SQLITE_OK) {
      return rc;
    }

    // 2. clear validity bit
    rc =
        vec0Update_Delete_ClearValidity(p, chunk_id, chunk_offset, &chunkEmpty);
    if (rc != SQLITE_OK) {
      return rc;
    }

    // 3. zero out rowid in chunks.rowids
    rc = vec0Update_Delete_ClearRowid(p, chunk_id, chunk_offset);
    if (rc != SQLITE_OK) {
      return rc;
    }

    // 4. zero out any data in vector chunks tables
    rc = vec0Update_Delete_ClearVectors(p, chunk_id, chunk_offset);
    if (rc != SQLITE_OK) {
      return rc;
    }

#if SQLITE_VEC_ENABLE_RESCORE
    // 4b. zero out quantized data in rescore chunk tables, delete from rescore vectors
    rc = rescore_on_delete(p, chunk_id, chunk_offset, rowid);
    if (rc != SQLITE_OK) {
      return rc;
    }
#endif
  }

  // 5. delete from _rowids table
  rc = vec0Update_Delete_DeleteRowids(p, rowid);
  if (rc != SQLITE_OK) {
    return rc;
  }

  // 6. delete any auxiliary rows
  if(p->numAuxiliaryColumns > 0 || p->storage) {
    rc = vec0Update_Delete_DeleteAux(p, rowid);
    if (rc != SQLITE_OK) {
      return rc;
    }
  }

  // 7. delete metadata and reclaim chunk (only when using chunk-based storage)
  if (!vec0_all_columns_diskann(p)) {
    for(int i = 0; i < p->numMetadataColumns; i++) {
      rc = vec0Update_Delete_ClearMetadata(p, i, rowid, chunk_id, chunk_offset);
      if (rc != SQLITE_OK) {
        return rc;
      }
    }

    // 8. reclaim chunk if fully empty
    if (chunkEmpty) {
      rc = vec0Update_Delete_DeleteChunk(p, chunk_id);
      if (rc != SQLITE_OK) {
        return rc;
      }
    }
  }

#if SQLITE_VEC_ENABLE_HNSW
  for (int i = 0; i < p->numVectorColumns; i++) {
    if (p->vector_columns[i].index_type != VEC0_INDEX_TYPE_HNSW) continue;
    rc = hnsw_delete(p, i, rowid);
    if (rc != SQLITE_OK) return rc;
  }
#endif

#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  // 7. delete from IVF index
  for (int i = 0; i < p->numVectorColumns; i++) {
    if (p->vector_columns[i].index_type != VEC0_INDEX_TYPE_IVF) continue;
    rc = ivf_delete(p, i, rowid);
    if (rc != SQLITE_OK) return rc;
  }
#endif

  return SQLITE_OK;
}

int vec0Update_UpdateAuxColumn(vec0_vtab *p, int auxiliary_column_idx, sqlite3_value * value, i64 rowid) {
  int rc;
  sqlite3_stmt *stmt;
  if (p->storage) {
    return vec0_storage_error(
        p, p->storage->xSet(p->storageHandle, rowid, auxiliary_column_idx, value));
  }
  const char * zSql = sqlite3_mprintf("UPDATE " VEC0_SHADOW_AUXILIARY_NAME " SET value%02d = ? WHERE rowid = ?", p->schemaName, p->tableName, auxiliary_column_idx);
  if(!zSql) {
    return SQLITE_NOMEM;
  }
  rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmt, NULL);
  if(rc != SQLITE_OK) {
    return rc;
  }
  sqlite3_bind_value(stmt, 1, value);
  sqlite3_bind_int64(stmt, 2, rowid);
  rc = sqlite3_step(stmt);
  if(rc != SQLITE_DONE) {
    sqlite3_finalize(stmt);
    return SQLITE_ERROR;
  }
  sqlite3_finalize(stmt);
  return SQLITE_OK;
}

int vec0Update_UpdateVectorColumn(vec0_vtab *p, i64 chunk_id, i64 chunk_offset,
                                  int i, sqlite3_value *valueVector, i64 rowid) {
  int rc;
#if !SQLITE_VEC_ENABLE_RESCORE
  UNUSED_PARAMETER(rowid);
#endif

  char *pzError;
  size_t dimensions;
  enum VectorElementType elementType;
  void *vector;
  vector_cleanup cleanup = vector_cleanup_noop;
  // https://github.com/asg017/sqlite-vec/issues/53
  rc = vector_from_value(valueVector, &vector, &dimensions, &elementType,
                         &cleanup, &pzError);
  if (rc != SQLITE_OK) {
    // IMP: V15203_32042
    vtab_set_error(
        &p->base, "Updated vector for the \"%.*s\" column is invalid: %z",
        p->vector_columns[i].name_length, p->vector_columns[i].name, pzError);
    rc = SQLITE_ERROR;
    goto cleanup;
  }
  if (elementType != p->vector_columns[i].element_type) {
    // IMP: V03643_20481
    vtab_set_error(
        &p->base,
        "Updated vector for the \"%.*s\" column is expected to be of type "
        "%s, but a %s vector was provided.",
        p->vector_columns[i].name_length, p->vector_columns[i].name,
        vector_subtype_name(p->vector_columns[i].element_type),
        vector_subtype_name(elementType));
    rc = SQLITE_ERROR;
    goto cleanup;
  }
  if (dimensions != p->vector_columns[i].dimensions) {
    // IMP: V25739_09810
    vtab_set_error(
        &p->base,
        "Dimension mismatch for new updated vector for the \"%.*s\" column. "
        "Expected %d dimensions but received %d.",
        p->vector_columns[i].name_length, p->vector_columns[i].name,
        p->vector_columns[i].dimensions, dimensions);
    rc = SQLITE_ERROR;
    goto cleanup;
  }

  if (p->storage) {
    rc = vec0_storage_error(p, p->storage->xSetVector(p->storageHandle, rowid, i, vector));
    goto cleanup;
  }

#if SQLITE_VEC_ENABLE_RESCORE
  if (p->vector_columns[i].index_type == VEC0_INDEX_TYPE_RESCORE) {
    // For rescore columns, update _rescore_vectors and _rescore_chunks
    struct VectorColumnDefinition *col = &p->vector_columns[i];
    size_t qsize = rescore_quantized_byte_size(col);
    size_t fsize = vector_column_byte_size(*col);

    // 1. Update quantized chunk
    {
      void *qbuf = sqlite3_malloc(qsize);
      if (!qbuf) { rc = SQLITE_NOMEM; goto cleanup; }
      switch (col->rescore.quantizer_type) {
      case VEC0_RESCORE_QUANTIZER_BIT:
        rescore_quantize_float_to_bit((const float *)vector, (uint8_t *)qbuf, col->dimensions);
        break;
      case VEC0_RESCORE_QUANTIZER_INT8:
        rescore_quantize_float_to_int8((const float *)vector, (int8_t *)qbuf, col->dimensions);
        break;
      }
      sqlite3_blob *blobQ = NULL;
      rc = sqlite3_blob_open(p->db, p->schemaName,
                             p->shadowRescoreChunksNames[i], "vectors",
                             chunk_id, 1, &blobQ);
      if (rc != SQLITE_OK) { sqlite3_free(qbuf); goto cleanup; }
      rc = sqlite3_blob_write(blobQ, qbuf, qsize, chunk_offset * qsize);
      sqlite3_free(qbuf);
      int brc2 = sqlite3_blob_close(blobQ);
      if (rc != SQLITE_OK) goto cleanup;
      if (brc2 != SQLITE_OK) { rc = brc2; goto cleanup; }
    }

    // 2. Update float vector in _rescore_vectors (keyed by user rowid)
    {
      char *zSql = sqlite3_mprintf(
          "UPDATE \"%w\".\"%w\" SET vector = ? WHERE rowid = ?",
          p->schemaName, p->shadowRescoreVectorsNames[i]);
      if (!zSql) { rc = SQLITE_NOMEM; goto cleanup; }
      sqlite3_stmt *stmtUp;
      rc = sqlite3_prepare_v2(p->db, zSql, -1, &stmtUp, NULL);
      sqlite3_free(zSql);
      if (rc != SQLITE_OK) goto cleanup;
      sqlite3_bind_blob(stmtUp, 1, vector, fsize, SQLITE_TRANSIENT);
      sqlite3_bind_int64(stmtUp, 2, rowid);
      rc = sqlite3_step(stmtUp);
      sqlite3_finalize(stmtUp);
      if (rc != SQLITE_DONE) { rc = SQLITE_ERROR; goto cleanup; }
    }

    rc = SQLITE_OK;
    goto cleanup;
  }
#endif

  rc = vec0_flat_write(p, i, chunk_id, chunk_offset, vector);

cleanup:
  cleanup(vector);
  return rc;
}

int vec0Update_Update(sqlite3_vtab *pVTab, int argc, sqlite3_value **argv) {
  UNUSED_PARAMETER(argc);
  vec0_vtab *p = (vec0_vtab *)pVTab;
  int rc;
  i64 chunk_id;
  i64 chunk_offset;

  i64 rowid;
  if (p->pkIsText) {
    const char *a = (const char *)sqlite3_value_text(argv[0]);
    const char *b = (const char *)sqlite3_value_text(argv[1]);
    // IMP: V08886_25725
    if ((sqlite3_value_bytes(argv[0]) != sqlite3_value_bytes(argv[1])) ||
        strncmp(a, b, sqlite3_value_bytes(argv[0])) != 0) {
      vtab_set_error(pVTab,
                     "UPDATEs on vec0 primary key values are not allowed.");
      return SQLITE_ERROR;
    }
    rc = vec0_rowid_from_id(p, argv[0], &rowid);
    if (rc != SQLITE_OK) {
      return rc;
    }
  } else {
    rowid = sqlite3_value_int64(argv[0]);
    // SQLite passes both the replacement rowid and the visible ID column.
    // An UPDATE can target the visible ID or a rowid alias.
    sqlite3_value *id = argv[2 + VEC0_COLUMN_ID];
    if (sqlite3_value_type(argv[1]) != SQLITE_INTEGER ||
        sqlite3_value_int64(argv[1]) != rowid ||
        sqlite3_value_type(id) != SQLITE_INTEGER ||
        sqlite3_value_int64(id) != rowid) {
      vtab_set_error(pVTab,
                     "UPDATEs on vec0 primary key values are not allowed.");
      return SQLITE_ERROR;
    }
  }

  // 1) get chunk_id and chunk_offset from _rowids
  rc = vec0_get_chunk_position(p, rowid, NULL, &chunk_id, &chunk_offset);
  if (rc != SQLITE_OK) {
    return rc;
  }

  // 2) update any partition key values
  for (int i = 0; i < vec0_num_defined_user_columns(p); i++) {
    if(p->user_column_kinds[i] != SQLITE_VEC0_USER_COLUMN_KIND_PARTITION) {
      continue;
    }
    sqlite3_value * value = argv[2+VEC0_COLUMN_USERN_START + i];
    if(sqlite3_value_nochange(value)) {
      continue;
    }
    vtab_set_error(pVTab, "UPDATE on partition key columns are not supported yet. ");
    return SQLITE_ERROR;
  }

  // 3) handle auxiliary column updates
  for (int i = 0; i < vec0_num_defined_user_columns(p); i++) {
    if(p->user_column_kinds[i] != SQLITE_VEC0_USER_COLUMN_KIND_AUXILIARY) {
      continue;
    }
    int auxiliary_column_idx = p->user_column_idxs[i];
    sqlite3_value * value = argv[2+VEC0_COLUMN_USERN_START + i];
    if(sqlite3_value_nochange(value)) {
      continue;
    }
    rc = vec0Update_UpdateAuxColumn(p, auxiliary_column_idx, value, rowid);
    if(rc != SQLITE_OK) {
      return SQLITE_ERROR;
    }
  }

  // 4) handle metadata column updates
  for (int i = 0; i < vec0_num_defined_user_columns(p); i++) {
    if(p->user_column_kinds[i] != SQLITE_VEC0_USER_COLUMN_KIND_METADATA) {
      continue;
    }
    int metadata_column_idx = p->user_column_idxs[i];
    sqlite3_value * value = argv[2+VEC0_COLUMN_USERN_START + i];
    if(sqlite3_value_nochange(value)) {
      continue;
    }
    rc = vec0_validate_metadata_value(p, metadata_column_idx, value);
    if (rc != SQLITE_OK) {
      return rc;
    }
    rc = vec0_write_metadata_value(p, metadata_column_idx, rowid, chunk_id, chunk_offset, value, 1);
    if(rc != SQLITE_OK) {
      return rc;
    }
  }

  // 5) iterate over all new vectors, update the vectors
  for (int i = 0; i < vec0_num_defined_user_columns(p); i++) {
    if(p->user_column_kinds[i] != SQLITE_VEC0_USER_COLUMN_KIND_VECTOR) {
      continue;
    }
    int vector_idx = p->user_column_idxs[i];
    sqlite3_value *valueVector = argv[2 + VEC0_COLUMN_USERN_START + i];
    // in vec0Column, we check sqlite3_vtab_nochange() on vector columns.
    // If the vector column isn't being changed, we return NULL;
    // That's not great, that means vector columns can never be NULLABLE
    // (bc we cant distinguish if an updated vector is truly NULL or nochange).
    // Also it means that if someone tries to run `UPDATE v SET X = NULL`,
    // we can't effectively detect and raise an error.
    // A better solution would be to use a custom result_type for "empty",
    // but subtypes don't appear to survive xColumn -> xUpdate, it's always 0.
    // So for now, we'll just use NULL and warn people to not SET X = NULL
    // in the docs.
    if (sqlite3_value_type(valueVector) == SQLITE_NULL) {
      continue;
    }

    // Block vector UPDATE for index types that don't implement it —
    // the DiskANN graph / IVF lists would become stale.
    {
      enum Vec0IndexType idx_type = p->vector_columns[vector_idx].index_type;
      const char *idx_name = NULL;
      if (idx_type == VEC0_INDEX_TYPE_DISKANN) idx_name = "DiskANN";
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
      else if (idx_type == VEC0_INDEX_TYPE_IVF) idx_name = "IVF";
#endif
      if (idx_name) {
        vtab_set_error(
          &p->base,
          "UPDATE on vector column \"%.*s\" is not supported for %s indexes.",
          p->vector_columns[vector_idx].name_length,
          p->vector_columns[vector_idx].name,
          idx_name);
        return SQLITE_ERROR;
      }
#if SQLITE_VEC_ENABLE_HNSW
      // HNSW re-links the node: delete it from the graph, insert it again.
      if (idx_type == VEC0_INDEX_TYPE_HNSW) {
        struct VectorColumnDefinition *col = &p->vector_columns[vector_idx];
        void *vec;
        size_t dims;
        enum VectorElementType type;
        vector_cleanup cleanup;
        char *err;
        rc = vector_from_value(valueVector, &vec, &dims, &type, &cleanup, &err);
        if (rc != SQLITE_OK) {
          vtab_set_error(&p->base, "Updated vector for the \"%.*s\" column is invalid: %z",
                         col->name_length, col->name, err);
          return SQLITE_ERROR;
        }
        if (type != col->element_type || dims != col->dimensions) {
          cleanup(vec);
          vtab_set_error(&p->base,
                         "Updated vector for the \"%.*s\" column must be %s[%lld]",
                         col->name_length, col->name, vector_subtype_name(col->element_type),
                         (i64)col->dimensions);
          return SQLITE_ERROR;
        }
        rc = hnsw_update(p, vector_idx, rowid, vec);
        if (rc == SQLITE_OK && p->storage)
          rc = vec0_storage_error(p, p->storage->xSetVector(p->storageHandle, rowid, vector_idx, vec));
        cleanup(vec);
        if (rc != SQLITE_OK) return rc;
        continue;
      }
#endif
    }

    rc = vec0Update_UpdateVectorColumn(p, chunk_id, chunk_offset, vector_idx,
                                       valueVector, rowid);
    if (rc != SQLITE_OK) {
      return SQLITE_ERROR;
    }
  }

  return SQLITE_OK;
}

static int vec0Update(sqlite3_vtab *pVTab, int argc, sqlite3_value **argv,
                      sqlite_int64 *pRowid) {
  vec0_vtab *table = (vec0_vtab *)pVTab;
  if (argc > 1 && table->exact_columns) {
    int rank = 2 + vec0_exact_rank_idx(table);
    if (sqlite3_value_type(argv[rank]) != SQLITE_NULL ||
        sqlite3_value_type(argv[rank + 1]) != SQLITE_NULL) {
      vtab_set_error(pVTab, "exact_rank and exact_k are read-only");
      return SQLITE_ERROR;
    }
  }
  // DELETE operation
  if (argc == 1 && sqlite3_value_type(argv[0]) != SQLITE_NULL) {
    return vec0Update_Delete(pVTab, argv[0]);
  }
  // INSERT operation
  else if (argc > 1 && sqlite3_value_type(argv[0]) == SQLITE_NULL) {
    vec0_vtab *p = (vec0_vtab *)pVTab;
    // FTS5-style command dispatch via hidden column named after table
    if (p->hasCommandColumn) {
      sqlite3_value *cmdVal = argv[2 + vec0_column_command_idx(p)];
      if (sqlite3_value_type(cmdVal) == SQLITE_TEXT) {
        int frc = vec0_flat_flush(p);
        if (frc != SQLITE_OK) return frc;
        const char *cmd = (const char *)sqlite3_value_text(cmdVal);
        int cmdRc = SQLITE_EMPTY;
#if SQLITE_VEC_ENABLE_RESCORE
        cmdRc = rescore_handle_command(p, cmd);
#endif
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
        if (cmdRc == SQLITE_EMPTY)
          cmdRc = ivf_handle_command(p, cmd, argc, argv);
#endif
#if SQLITE_VEC_ENABLE_DISKANN
        if (cmdRc == SQLITE_EMPTY)
          cmdRc = diskann_handle_command(p, cmd);
#endif
#if SQLITE_VEC_ENABLE_HNSW
        if (cmdRc == SQLITE_EMPTY)
          cmdRc = hnsw_handle_command(p, cmd);
#endif
        if (cmdRc == SQLITE_EMPTY && p->storage && p->storage->iVersion >= 2 && p->storage->xCommand) {
          cmdRc = p->storage->xCommand(p->storageHandle, cmd);
          if (cmdRc != SQLITE_OK && cmdRc != SQLITE_EMPTY) return vec0_storage_error(p, cmdRc);
        }
        if (cmdRc == SQLITE_EMPTY) {
          vtab_set_error(pVTab, "unknown vec0 command: '%s'", cmd);
          return SQLITE_ERROR;
        }
        return cmdRc;
      }
    }
    return vec0Update_Insert(pVTab, argc, argv, pRowid);
  }
  // UPDATE operation
  else if (argc > 1 && sqlite3_value_type(argv[0]) != SQLITE_NULL) {
    return vec0Update_Update(pVTab, argc, argv);
  } else {
    vtab_set_error(pVTab, "Unrecognized xUpdate operation provided for vec0.");
    return SQLITE_ERROR;
  }
}

static int vec0ShadowName(const char *zName) {
  static const char vectorPrefix[] = "vector_chunks";
  if (sqlite3_strnicmp(zName, vectorPrefix, sizeof(vectorPrefix) - 1) == 0) {
    const char *suffix = zName + sizeof(vectorPrefix) - 1;
    if (strlen(suffix) != 2 || suffix[0] < '0' || suffix[0] > '9' ||
        suffix[1] < '0' || suffix[1] > '9') {
      return 0;
    }
    return (suffix[0] - '0') * 10 + suffix[1] - '0' < VEC0_MAX_VECTOR_COLUMNS;
  }

  static const char *azName[] = {
    "rowids", "chunks", "auxiliary", "info",

  // Up to VEC0_MAX_METADATA_COLUMNS
  // TODO be smarter about this man
  "metadatachunks00",
  "metadatachunks01",
  "metadatachunks02",
  "metadatachunks03",
  "metadatachunks04",
  "metadatachunks05",
  "metadatachunks06",
  "metadatachunks07",
  "metadatachunks08",
  "metadatachunks09",
  "metadatachunks10",
  "metadatachunks11",
  "metadatachunks12",
  "metadatachunks13",
  "metadatachunks14",
  "metadatachunks15",

  // Up to
  "metadatatext00",
  "metadatatext01",
  "metadatatext02",
  "metadatatext03",
  "metadatatext04",
  "metadatatext05",
  "metadatatext06",
  "metadatatext07",
  "metadatatext08",
  "metadatatext09",
  "metadatatext10",
  "metadatatext11",
  "metadatatext12",
  "metadatatext13",
  "metadatatext14",
  "metadatatext15",
  };

  for (size_t i = 0; i < sizeof(azName) / sizeof(azName[0]); i++) {
    if (sqlite3_stricmp(zName, azName[i]) == 0)
      return 1;
  }
  return 0;
}

static int vec0Begin(sqlite3_vtab *pVTab) {
  UNUSED_PARAMETER(pVTab);
  return SQLITE_OK;
}
static int vec0Sync(sqlite3_vtab *pVTab) {
  vec0_vtab *p = (vec0_vtab *)pVTab;
  int frc = vec0_flat_flush(p);
  if (frc != SQLITE_OK) return frc;
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  int irc = ivf_flush(p);
  if (irc != SQLITE_OK) return irc;
#endif
#if SQLITE_VEC_ENABLE_HNSW
  int rc = hnsw_flush_all(p);
  if (rc != SQLITE_OK) return rc;
#endif
  vec0_free_resources(p);
  return p->storage ? vec0_storage_error(p, p->storage->xSync(p->storageHandle)) : SQLITE_OK;
}
static int vec0Commit(sqlite3_vtab *pVTab) {
  vec0_vtab *p = (vec0_vtab *)pVTab;
#if SQLITE_VEC_ENABLE_HNSW
  hnsw_cache_after_commit(p);
#endif
  return p->storage ? vec0_storage_error(p, p->storage->xCommit(p->storageHandle)) : SQLITE_OK;
}
// Rollbacks undo shadow-table writes that in-memory index caches mirror.
static int vec0Rollback(sqlite3_vtab *pVTab) {
  vec0_vtab *p = (vec0_vtab *)pVTab;
  vec0_flat_clear(p);
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  ivf_buffer_clear(p);
#endif
#if SQLITE_VEC_ENABLE_HNSW
  hnsw_cache_clear_all(p);
#endif
  return p->storage ? vec0_storage_error(p, p->storage->xRollback(p->storageHandle)) : SQLITE_OK;
}
// Persist older dirty lists before SQLite opens the new rollback boundary.
static int vec0Savepoint(sqlite3_vtab *pVTab, int iSavepoint) {
  vec0_vtab *p = (vec0_vtab *)pVTab;
  int frc = vec0_flat_flush(p);
  if (frc != SQLITE_OK) return frc;
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  int irc = ivf_flush(p);
  if (irc != SQLITE_OK) return irc;
#endif
#if SQLITE_VEC_ENABLE_HNSW
  int rc = hnsw_flush_all(p);
  if (rc != SQLITE_OK) return rc;
#endif
  return p->storage
             ? vec0_storage_error(p, p->storage->xSavepoint(p->storageHandle, iSavepoint))
             : SQLITE_OK;
}
static int vec0Release(sqlite3_vtab *pVTab, int iSavepoint) {
  vec0_vtab *p = (vec0_vtab *)pVTab;
  return p->storage
             ? vec0_storage_error(p, p->storage->xRelease(p->storageHandle, iSavepoint))
             : SQLITE_OK;
}
// Called when a statement fails inside a transaction, and on ROLLBACK TO.
static int vec0RollbackTo(sqlite3_vtab *pVTab, int iSavepoint) {
  vec0_vtab *p = (vec0_vtab *)pVTab;
  if (!p->flatFlushing) vec0_flat_clear(p);
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  // A nested shadow UPDATE rollback does not undo the pending logical writes.
  if (!p->ivfFlushing) ivf_buffer_clear(p);
#endif
#if SQLITE_VEC_ENABLE_HNSW
  hnsw_cache_rollback_to(p);
#endif
  return p->storage
             ? vec0_storage_error(p, p->storage->xRollbackTo(p->storageHandle, iSavepoint))
             : SQLITE_OK;
}

/**
 * xRename implementation for vec0.
 * Renames all shadow tables to match the new virtual table name,
 * then updates cached table names and finalizes stale prepared statements.
 */
static int vec0Rename(sqlite3_vtab *pVtab, const char *zNew) {
  vec0_vtab *p = (vec0_vtab *)pVtab;
  int rc = vec0_flat_flush(p);
  if (rc != SQLITE_OK) return rc;
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  rc = ivf_flush(p);
  if (rc != SQLITE_OK) return rc;
#endif

  // Build a single SQL string with ALTER TABLE RENAME for every shadow table.
  sqlite3_str *s = sqlite3_str_new(p->db);

  // Core shadow tables (always present)
  sqlite3_str_appendf(s,
    "ALTER TABLE \"%w\".\"%w_info\" RENAME TO \"%w_info\";",
    p->schemaName, p->tableName, zNew);
  sqlite3_str_appendf(s,
    "ALTER TABLE \"%w\".\"%w_rowids\" RENAME TO \"%w_rowids\";",
    p->schemaName, p->tableName, zNew);
  sqlite3_str_appendf(s,
    "ALTER TABLE \"%w\".\"%w_chunks\" RENAME TO \"%w_chunks\";",
    p->schemaName, p->tableName, zNew);

  // Auxiliary columns: a storage provider renames its own data; otherwise
  // the _auxiliary shadow table (only if auxiliary columns exist).
  if (p->storage) {
    rc = vec0_storage_error(p, p->storage->xRename(p->storageHandle, zNew));
    if (rc != SQLITE_OK) {
      sqlite3_free(sqlite3_str_finish(s));
      return rc;
    }
  } else if (p->numAuxiliaryColumns > 0) {
    sqlite3_str_appendf(s,
      "ALTER TABLE \"%w\".\"%w_auxiliary\" RENAME TO \"%w_auxiliary\";",
      p->schemaName, p->tableName, zNew);
  }

  // Per-vector-column shadow tables
  for (int i = 0; i < p->numVectorColumns; i++) {
    // Non-FLAT columns (rescore, IVF, DiskANN) don't create _vector_chunks
    // (mirror the guard in vec0_init around VEC0_SHADOW_VECTOR_N_CREATE).
    if (vec0_column_in_chunks(p, i)) {
      sqlite3_str_appendf(s,
        "ALTER TABLE \"%w\".\"%w_vector_chunks%02d\" RENAME TO \"%w_vector_chunks%02d\";",
        p->schemaName, p->tableName, i, zNew, i);
    }

#if SQLITE_VEC_ENABLE_RESCORE
    if (p->shadowRescoreChunksNames[i]) {
      sqlite3_str_appendf(s,
        "ALTER TABLE \"%w\".\"%w_rescore_chunks%02d\" RENAME TO \"%w_rescore_chunks%02d\";",
        p->schemaName, p->tableName, i, zNew, i);
      sqlite3_str_appendf(s,
        "ALTER TABLE \"%w\".\"%w_rescore_vectors%02d\" RENAME TO \"%w_rescore_vectors%02d\";",
        p->schemaName, p->tableName, i, zNew, i);
    }
#endif

#if SQLITE_VEC_ENABLE_DISKANN
    if (p->shadowVectorsNames[i]) {
      sqlite3_str_appendf(s,
        "ALTER TABLE \"%w\".\"%w_vectors%02d\" RENAME TO \"%w_vectors%02d\";",
        p->schemaName, p->tableName, i, zNew, i);
      sqlite3_str_appendf(s,
        "ALTER TABLE \"%w\".\"%w_diskann_nodes%02d\" RENAME TO \"%w_diskann_nodes%02d\";",
        p->schemaName, p->tableName, i, zNew, i);
      sqlite3_str_appendf(s,
        "ALTER TABLE \"%w\".\"%w_diskann_buffer%02d\" RENAME TO \"%w_diskann_buffer%02d\";",
        p->schemaName, p->tableName, i, zNew, i);
    }
#endif
  }

#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  for (int i = 0; i < p->numVectorColumns; i++) {
    if (p->shadowIvfCellsNames[i]) {
      sqlite3_str_appendf(s,
        "ALTER TABLE \"%w\".\"%w_ivf_centroids%02d\" RENAME TO \"%w_ivf_centroids%02d\";",
        p->schemaName, p->tableName, i, zNew, i);
      sqlite3_str_appendf(s,
        "ALTER TABLE \"%w\".\"%w_ivf_cells%02d\" RENAME TO \"%w_ivf_cells%02d\";",
        p->schemaName, p->tableName, i, zNew, i);
      sqlite3_str_appendf(s,
        "ALTER TABLE \"%w\".\"%w_ivf_rowid_map%02d\" RENAME TO \"%w_ivf_rowid_map%02d\";",
        p->schemaName, p->tableName, i, zNew, i);
      // _ivf_vectors is only created when quantizer != none
      // (mirror ivf_create_shadow_tables in sqlite-vec-ivf.c).
      if (p->vector_columns[i].ivf.quantizer != VEC0_IVF_QUANTIZER_NONE) {
        sqlite3_str_appendf(s,
          "ALTER TABLE \"%w\".\"%w_ivf_vectors%02d\" RENAME TO \"%w_ivf_vectors%02d\";",
          p->schemaName, p->tableName, i, zNew, i);
      }
    }
  }
#endif

#if SQLITE_VEC_ENABLE_HNSW
  for (int i = 0; i < p->numVectorColumns; i++) {
    if (p->vector_columns[i].index_type != VEC0_INDEX_TYPE_HNSW) continue;
    sqlite3_str_appendf(s,
      "ALTER TABLE \"%w\".\"%w_hnsw_nodes%02d\" RENAME TO \"%w_hnsw_nodes%02d\";",
      p->schemaName, p->tableName, i, zNew, i);
    sqlite3_str_appendf(s,
      "ALTER TABLE \"%w\".\"%w_hnsw_edges%02d\" RENAME TO \"%w_hnsw_edges%02d\";",
      p->schemaName, p->tableName, i, zNew, i);
  }
#endif

  // Per-metadata-column shadow tables
  for (int i = 0; i < p->numMetadataColumns; i++) {
    sqlite3_str_appendf(s,
      "ALTER TABLE \"%w\".\"%w_metadatachunks%02d\" RENAME TO \"%w_metadatachunks%02d\";",
      p->schemaName, p->tableName, i, zNew, i);
    if (p->metadata_columns[i].kind == VEC0_METADATA_COLUMN_KIND_TEXT) {
      sqlite3_str_appendf(s,
        "ALTER TABLE \"%w\".\"%w_metadatatext%02d\" RENAME TO \"%w_metadatatext%02d\";",
        p->schemaName, p->tableName, i, zNew, i);
    }
  }

  char *zSql = sqlite3_str_finish(s);
  if (!zSql) {
    return SQLITE_NOMEM;
  }

  rc = sqlite3_exec(p->db, zSql, 0, 0, 0);
  sqlite3_free(zSql);
  if (rc != SQLITE_OK) {
    return rc;
  }

  // Finalize all prepared statements — they reference old table names.
  vec0_free_resources(p);

  // Update cached table name
  sqlite3_free(p->tableName);
  p->tableName = sqlite3_mprintf("%s", zNew);
  if (!p->tableName) return SQLITE_NOMEM;

  // Update cached shadow table names
  sqlite3_free(p->shadowRowidsName);
  p->shadowRowidsName = sqlite3_mprintf("%s_rowids", zNew);

  sqlite3_free(p->shadowChunksName);
  p->shadowChunksName = sqlite3_mprintf("%s_chunks", zNew);

  for (int i = 0; i < p->numVectorColumns; i++) {
    sqlite3_free(p->shadowVectorChunksNames[i]);
    p->shadowVectorChunksNames[i] =
        sqlite3_mprintf("%s_vector_chunks%02d", zNew, i);

#if SQLITE_VEC_ENABLE_RESCORE
    if (p->shadowRescoreChunksNames[i]) {
      sqlite3_free(p->shadowRescoreChunksNames[i]);
      p->shadowRescoreChunksNames[i] =
          sqlite3_mprintf("%s_rescore_chunks%02d", zNew, i);
      sqlite3_free(p->shadowRescoreVectorsNames[i]);
      p->shadowRescoreVectorsNames[i] =
          sqlite3_mprintf("%s_rescore_vectors%02d", zNew, i);
    }
#endif

#if SQLITE_VEC_ENABLE_DISKANN
    if (p->shadowVectorsNames[i]) {
      sqlite3_free(p->shadowVectorsNames[i]);
      p->shadowVectorsNames[i] =
          sqlite3_mprintf("%s_vectors%02d", zNew, i);
      sqlite3_free(p->shadowDiskannNodesNames[i]);
      p->shadowDiskannNodesNames[i] =
          sqlite3_mprintf("%s_diskann_nodes%02d", zNew, i);
    }
#endif
  }

#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  for (int i = 0; i < p->numVectorColumns; i++) {
    if (p->shadowIvfCellsNames[i]) {
      sqlite3_free(p->shadowIvfCellsNames[i]);
      p->shadowIvfCellsNames[i] =
          sqlite3_mprintf("%s_ivf_cells%02d", zNew, i);
    }
  }
#endif

  for (int i = 0; i < p->numMetadataColumns; i++) {
    sqlite3_free(p->shadowMetadataChunksNames[i]);
    p->shadowMetadataChunksNames[i] =
        sqlite3_mprintf("%s_metadatachunks%02d", zNew, i);
  }

  return SQLITE_OK;
}

#if SQLITE_VERSION_NUMBER >= 3044000
static int vec0_integrity_prepare(sqlite3 *db, char *sql, sqlite3_stmt **stmt) {
  if (!sql) return SQLITE_NOMEM;
  int rc = sqlite3_prepare_v2(db, sql, -1, stmt, NULL);
  sqlite3_free(sql);
  return rc;
}

static int vec0_integrity_blob_has_size(sqlite3_stmt *stmt, int column, int bytes) {
  return sqlite3_column_type(stmt, column) == SQLITE_BLOB &&
         sqlite3_column_bytes(stmt, column) == bytes;
}

static int vec0_integrity_check_slots(sqlite3_stmt *chunks, sqlite3_stmt *mapping,
                                      int chunkSize, i64 *occupied, char **issue) {
  i64 chunk = sqlite3_column_int64(chunks, 0);
  if (sqlite3_column_type(chunks, 1) != SQLITE_INTEGER ||
      sqlite3_column_int64(chunks, 1) != chunkSize ||
      !vec0_integrity_blob_has_size(chunks, 2, chunkSize / CHAR_BIT) ||
      !vec0_integrity_blob_has_size(chunks, 3, chunkSize * (int)sizeof(i64))) {
    *issue = sqlite3_mprintf("invalid chunk layout for chunk %lld", chunk);
    return *issue ? SQLITE_OK : SQLITE_NOMEM;
  }

  u8 *validity = (u8 *)sqlite3_column_blob(chunks, 2);
  const u8 *rowids = sqlite3_column_blob(chunks, 3);
  if (!validity || !rowids) return SQLITE_NOMEM;

  for (int slot = 0; slot < chunkSize; slot++) {
    if (!bitmap_get(validity, slot)) continue;
    i64 rowid;
    memcpy(&rowid, rowids + slot * sizeof(rowid), sizeof(rowid));
    sqlite3_bind_int64(mapping, 1, rowid);
    sqlite3_bind_int64(mapping, 2, chunk);
    sqlite3_bind_int(mapping, 3, slot);
    int rc = sqlite3_step(mapping);
    if (rc == SQLITE_DONE) {
      *issue = sqlite3_mprintf("chunk %lld slot %d (rowid %lld) does not match its rowid mapping",
                               chunk, slot, rowid);
      return *issue ? SQLITE_OK : SQLITE_NOMEM;
    }
    if (rc != SQLITE_ROW) return rc;
    sqlite3_reset(mapping);
    (*occupied)++;
  }
  return SQLITE_OK;
}

static int vec0_integrity_check_chunks(vec0_vtab *p, const char *schema,
                                       const char *table, char **issue) {
  sqlite3_stmt *chunks = NULL;
  sqlite3_stmt *mapping = NULL;
  sqlite3_stmt *count = NULL;
  i64 occupied = 0;
  int rc = vec0_integrity_prepare(p->db, sqlite3_mprintf(
      "SELECT chunk_id, size, validity, rowids FROM " VEC0_SHADOW_CHUNKS_NAME,
      schema, table), &chunks);
  if (rc != SQLITE_OK) goto cleanup;

  rc = vec0_integrity_prepare(p->db, sqlite3_mprintf(
      "SELECT 1 FROM " VEC0_SHADOW_ROWIDS_NAME
      " WHERE rowid = ?1 AND chunk_id IS ?2 AND chunk_offset IS ?3",
      schema, table), &mapping);
  if (rc != SQLITE_OK) goto cleanup;

  while ((rc = sqlite3_step(chunks)) == SQLITE_ROW) {
    rc = vec0_integrity_check_slots(chunks, mapping, p->chunk_size, &occupied, issue);
    if (rc != SQLITE_OK || *issue) goto cleanup;
  }
  if (rc != SQLITE_DONE) goto cleanup;

  // Each live slot matched a distinct rowid. A different total means a
  // _rowids entry has no corresponding live slot.
  rc = vec0_integrity_prepare(p->db, sqlite3_mprintf(
      "SELECT count(*) FROM " VEC0_SHADOW_ROWIDS_NAME, schema, table), &count);
  if (rc != SQLITE_OK) goto cleanup;
  rc = sqlite3_step(count);
  if (rc == SQLITE_ROW) {
    rc = SQLITE_OK;
    i64 rows = sqlite3_column_int64(count, 0);
    if (rows != occupied) {
      *issue = sqlite3_mprintf("row count does not match live chunk slots (%lld rows, %lld slots)",
                               rows, occupied);
      if (!*issue) rc = SQLITE_NOMEM;
    }
  }

cleanup:
  sqlite3_finalize(count);
  sqlite3_finalize(mapping);
  sqlite3_finalize(chunks);
  return rc;
}

static int vec0_integrity_check_payload(vec0_vtab *p, const char *schema,
                                        const char *table, const char *shadow,
                                        const char *column, i64 bytes, char **issue) {
  sqlite3_stmt *stmt = NULL;
  int rc = vec0_integrity_prepare(p->db, sqlite3_mprintf(
      "SELECT c.chunk_id FROM " VEC0_SHADOW_CHUNKS_NAME " AS c "
      "LEFT JOIN \"%w\".\"%w\" AS b ON b._rowid_ = c.chunk_id "
      "WHERE b.rowid IS NOT c.chunk_id OR typeof(b.\"%w\") <> 'blob' "
      "OR length(b.\"%w\") <> %lld "
      "UNION ALL "
      "SELECT b._rowid_ FROM \"%w\".\"%w\" AS b "
      "LEFT JOIN " VEC0_SHADOW_CHUNKS_NAME " AS c ON c.chunk_id = b._rowid_ "
      "WHERE c.chunk_id IS NULL LIMIT 1",
      schema, table, schema, shadow, column, column, bytes,
      schema, shadow, schema, table), &stmt);
  if (rc != SQLITE_OK) return rc;
  rc = sqlite3_step(stmt);
  if (rc == SQLITE_ROW) {
    *issue = sqlite3_mprintf("invalid payload in %s at chunk %lld",
                             shadow, sqlite3_column_int64(stmt, 0));
    rc = *issue ? SQLITE_OK : SQLITE_NOMEM;
  } else if (rc == SQLITE_DONE) {
    rc = SQLITE_OK;
  }
  sqlite3_finalize(stmt);
  return rc;
}

static int vec0Integrity(sqlite3_vtab *pVtab, const char *schema,
                         const char *table, int flags, char **pzErr) {
  UNUSED_PARAMETER(flags); // Both PRAGMAs check the same vec0 invariants.
  vec0_vtab *p = (vec0_vtab *)pVtab;
  // DiskANN-only tables store rows without assigning chunk slots.
  if (vec0_all_columns_diskann(p)) return SQLITE_OK;

  char *issue = NULL;
  int rc = vec0_integrity_check_chunks(p, schema, table, &issue);
  for (int i = 0; rc == SQLITE_OK && !issue && i < p->numVectorColumns; i++) {
    if (!vec0_column_in_chunks(p, i)) continue;
    i64 bytes = p->chunk_size * vector_column_byte_size(p->vector_columns[i]);
    rc = vec0_integrity_check_payload(p, schema, table, p->shadowVectorChunksNames[i],
                                      "vectors", bytes, &issue);
  }
  for (int i = 0; rc == SQLITE_OK && !issue && i < p->numMetadataColumns; i++) {
    i64 bytes = vec0_metadata_chunk_size(p->metadata_columns[i].kind, p->chunk_size);
    rc = vec0_integrity_check_payload(p, schema, table, p->shadowMetadataChunksNames[i],
                                      "data", bytes, &issue);
  }
  if (issue) {
    *pzErr = sqlite3_mprintf("vec0 %s.%s: %s", schema, table, issue);
    sqlite3_free(issue);
    if (!*pzErr) return SQLITE_NOMEM;
  }
  return rc;
}
#endif

static sqlite3_module vec0Module = {
#if SQLITE_VERSION_NUMBER >= 3044000
    /* iVersion      */ 4,
#else
    /* iVersion      */ 3,
#endif
    /* xCreate       */ vec0Create,
    /* xConnect      */ vec0Connect,
    /* xBestIndex    */ vec0BestIndex,
    /* xDisconnect   */ vec0Disconnect,
    /* xDestroy      */ vec0Destroy,
    /* xOpen         */ vec0Open,
    /* xClose        */ vec0Close,
    /* xFilter       */ vec0Filter,
    /* xNext         */ vec0Next,
    /* xEof          */ vec0Eof,
    /* xColumn       */ vec0Column,
    /* xRowid        */ vec0Rowid,
    /* xUpdate       */ vec0Update,
    /* xBegin        */ vec0Begin,
    /* xSync         */ vec0Sync,
    /* xCommit       */ vec0Commit,
    /* xRollback     */ vec0Rollback,
    /* xFindFunction */ 0,
    /* xRename       */ vec0Rename,
    /* xSavepoint    */ vec0Savepoint,
    /* xRelease      */ vec0Release,
    /* xRollbackTo   */ vec0RollbackTo,
    /* xShadowName   */ vec0ShadowName,
#if SQLITE_VERSION_NUMBER >= 3044000
    /* xIntegrity    */ vec0Integrity,
#endif
};
#pragma endregion


#ifdef SQLITE_VEC_ENABLE_AVX
#define SQLITE_VEC_DEBUG_BUILD_AVX "avx"
#else
#define SQLITE_VEC_DEBUG_BUILD_AVX ""
#endif
#ifdef SQLITE_VEC_ENABLE_NEON
#define SQLITE_VEC_DEBUG_BUILD_NEON "neon"
#else
#define SQLITE_VEC_DEBUG_BUILD_NEON ""
#endif
#if SQLITE_VEC_ENABLE_RESCORE
#define SQLITE_VEC_DEBUG_BUILD_RESCORE "rescore"
#else
#define SQLITE_VEC_DEBUG_BUILD_RESCORE ""
#endif

#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
#define SQLITE_VEC_DEBUG_BUILD_IVF "ivf"
#else
#define SQLITE_VEC_DEBUG_BUILD_IVF ""
#endif

#if SQLITE_VEC_ENABLE_DISKANN
#define SQLITE_VEC_DEBUG_BUILD_DISKANN "diskann"
#else
#define SQLITE_VEC_DEBUG_BUILD_DISKANN ""
#endif

#if VEC_EXACT_FLAT
#define SQLITE_VEC_DEBUG_EXACT " exact_flat"
#else
#define SQLITE_VEC_DEBUG_EXACT ""
#endif

#define SQLITE_VEC_DEBUG_BUILD                                                 \
  SQLITE_VEC_DEBUG_BUILD_AVX                                                   \
      " " SQLITE_VEC_DEBUG_BUILD_NEON " " SQLITE_VEC_DEBUG_BUILD_RESCORE       \
      " " SQLITE_VEC_DEBUG_BUILD_IVF                                           \
      " " SQLITE_VEC_DEBUG_BUILD_DISKANN SQLITE_VEC_DEBUG_EXACT

#define SQLITE_VEC_DEBUG_STRING                                                \
  "Version: " SQLITE_VEC_VERSION "\n"                                          \
  "Date: " SQLITE_VEC_DATE "\n"                                                \
  "Commit: " SQLITE_VEC_SOURCE "\n"                                            \
  "Build flags: " SQLITE_VEC_DEBUG_BUILD

#include "sqlite-vec-batch.c"

#if SQLITE_VEC_ENABLE_WIDE_COSINE
// SQLite owns one allocation per group. Query bytes follow the bounded heap.
typedef struct {
  i64 used;
  int k, bytes;
  Vec0CosineHit hits[];
} CosineTopK;

static int cosine_blob_width(sqlite3_value *v) {
  unsigned tag = sqlite3_value_subtype(v);
  if (sqlite3_value_type(v) != SQLITE_BLOB ||
      (tag && tag != SQLITE_VEC_ELEMENT_TYPE_FLOAT32)) return 0;
  int n = sqlite3_value_bytes(v);
  return n > 0 && n % sizeof(f32) == 0 &&
         n <= SQLITE_VEC_VEC0_MAX_DIMENSIONS * (int)sizeof(f32) ? n : 0;
}

static void cosine_topk_step(sqlite3_context *ctx, int argc, sqlite3_value **v) {
  (void)argc;
  int bytes = cosine_blob_width(v[1]);
  i64 k = sqlite3_value_int64(v[3]);
  if (sqlite3_value_type(v[0]) != SQLITE_INTEGER ||
      sqlite3_value_type(v[3]) != SQLITE_INTEGER || k < 1 ||
      k > SQLITE_VEC_VEC0_K_MAX || !bytes || cosine_blob_width(v[2]) != bytes) {
    sqlite3_result_error(ctx, "Invalid vec_cosine_topk inputs", -1);
    return;
  }
  const u8 *row = sqlite3_value_blob(v[1]), *query = sqlite3_value_blob(v[2]);
  CosineTopK *s = sqlite3_aggregate_context(ctx,
      (int)(sizeof(*s) + k * sizeof(Vec0CosineHit) + bytes));
  if (!row || !query || !s) {
    sqlite3_result_error_nomem(ctx);
    return;
  }
  if (!s->k) {
    s->k = (int)k;
    s->bytes = bytes;
    memcpy(s->hits + s->k, query, bytes);
  } else if (s->k != k || s->bytes != bytes ||
             memcmp(s->hits + s->k, query, bytes) != 0) {
    sqlite3_result_error(ctx, "vec_cosine_topk requires a constant query and k", -1);
    return;
  }
  double score = vec0_wide_cosine(row, query, bytes / sizeof(f32));
  Vec0CosineHit hit = {isfinite(score) ? score : -INFINITY, sqlite3_value_int64(v[0])};
  vec0_cosine_offer(s->hits, &s->used, k, hit);
}

static void cosine_topk_final(sqlite3_context *ctx) {
  CosineTopK *s = sqlite3_aggregate_context(ctx, 0);
  if (!s || !s->used) {
    sqlite3_result_text(ctx, "[]", 2, SQLITE_STATIC);
    return;
  }
  qsort(s->hits, s->used, sizeof(*s->hits), vec0_cosine_order);
  sqlite3_str *out = sqlite3_str_new(sqlite3_context_db_handle(ctx));
  for (i64 i = 0; i < s->used; i++) {
    Vec0CosineHit h = s->hits[i];
    sqlite3_str_appendf(out, "%c[%lld,", i ? ',' : '[', h.id);
    if (isfinite(h.score)) sqlite3_str_appendf(out, "%!.17g]", h.score);
    else sqlite3_str_appendall(out, "null]");
  }
  sqlite3_str_appendchar(out, 1, ']');
  int rc = sqlite3_str_errcode(out);
  char *json = sqlite3_str_finish(out);
  if (rc != SQLITE_OK || !json) {
    sqlite3_free(json);
    sqlite3_result_error_code(ctx, rc == SQLITE_OK ? SQLITE_NOMEM : rc);
    return;
  }
  sqlite3_result_text(ctx, json, -1, sqlite3_free);
}
#endif

#if defined(SQLITE_VEC_ENABLE_STRICT) && SQLITE_VEC_ENABLE_STRICT
#include "sqlite-vec-strict.c"
#endif

#if defined(SQLITE_VEC_ENABLE_REDUCE) && SQLITE_VEC_ENABLE_REDUCE
#include "sqlite-vec-reduce.c"
#endif

SQLITE_VEC_API int sqlite3_vec_init(sqlite3 *db, char **pzErrMsg,
                                    const sqlite3_api_routines *pApi) {
#ifndef SQLITE_CORE
  SQLITE_EXTENSION_INIT2(pApi);
#else
  UNUSED_PARAMETER(pApi);
#endif
  int rc = SQLITE_OK;

#define DEFAULT_FLAGS (SQLITE_UTF8 | SQLITE_INNOCUOUS | SQLITE_DETERMINISTIC)

#if SQLITE_VEC_ENABLE_WIDE_COSINE
  rc = sqlite3_create_function_v2(db, "vec_cosine_topk", 4,
      SQLITE_UTF8 | SQLITE_DIRECTONLY | SQLITE_SUBTYPE, NULL, NULL,
      cosine_topk_step, cosine_topk_final, NULL);
  if (rc != SQLITE_OK) return rc;
#endif

#if defined(SQLITE_VEC_ENABLE_STRICT) && SQLITE_VEC_ENABLE_STRICT
  rc = sqlite3_create_function_v2(db, "vec_strict_knn", 4,
      SQLITE_UTF8 | SQLITE_DIRECTONLY | SQLITE_SUBTYPE, NULL, NULL,
      strictStep, strictFinal, NULL);
  if (rc != SQLITE_OK) return rc;
#endif

#if defined(SQLITE_VEC_ENABLE_REDUCE) && SQLITE_VEC_ENABLE_REDUCE
  rc = sqlite3_create_function_v2(db, "vec_reduce_pairs", 6,
                                  SQLITE_UTF8 | SQLITE_DIRECTONLY, NULL, NULL,
                                  vecPairsStep, vecPairsFinal, NULL);
  if (rc != SQLITE_OK) return rc;
#endif

  rc = sqlite3_create_function_v2(db, "vec_version", 0, DEFAULT_FLAGS,
                                  SQLITE_VEC_VERSION, _static_text_func, NULL,
                                  NULL, NULL);
  if (rc != SQLITE_OK) {
    return rc;
  }
  rc = sqlite3_create_function_v2(db, "vec_debug", 0, DEFAULT_FLAGS,
                                  SQLITE_VEC_DEBUG_STRING, _static_text_func,
                                  NULL, NULL, NULL);
  if (rc != SQLITE_OK) {
    return rc;
  }
  static struct {
    const char *zFName;
    void (*xFunc)(sqlite3_context *, int, sqlite3_value **);
    int nArg;
    int flags;
  } aFunc[] = {
      // clang-format off
    //{"vec_version",         _static_text_func,    0, DEFAULT_FLAGS,                                          (void *) SQLITE_VEC_VERSION },
    //{"vec_debug",           _static_text_func,    0, DEFAULT_FLAGS,                                          (void *) SQLITE_VEC_DEBUG_STRING },
    {"vec_distance_l2",     vec_distance_l2,      2, DEFAULT_FLAGS | SQLITE_SUBTYPE,                         },
    {"vec_distance_l1",     vec_distance_l1,      2, DEFAULT_FLAGS | SQLITE_SUBTYPE,                         },
    {"vec_distance_hamming",vec_distance_hamming, 2, DEFAULT_FLAGS | SQLITE_SUBTYPE,                         },
    {"vec_distance_cosine", vec_distance_cosine,  2, DEFAULT_FLAGS | SQLITE_SUBTYPE,                         },
    {"vec_distance_dot",    vec_distance_dot,     2, DEFAULT_FLAGS | SQLITE_SUBTYPE,                         },
    {"vec_distance_jaccard",vec_distance_jaccard, 2, DEFAULT_FLAGS | SQLITE_SUBTYPE,                         },
    {"vec_concat",          vec_concat,           2, DEFAULT_FLAGS | SQLITE_SUBTYPE | SQLITE_RESULT_SUBTYPE, },
    {"vec_sparse",          vec_sparse,           1, DEFAULT_FLAGS,                                          },
    {"vec_sparse_distance_dot",    vec_sparse_distance_dot,    2, DEFAULT_FLAGS,                         },
    {"vec_sparse_distance_cosine", vec_sparse_distance_cosine, 2, DEFAULT_FLAGS,                         },
    {"vec_sparse_to_json",  vec_sparse_to_json,   1, DEFAULT_FLAGS,                                          },
    {"vec_rrf",             vec_rrf,             -1, DEFAULT_FLAGS,                                          },
    {"vec_length",          vec_length,           1, DEFAULT_FLAGS | SQLITE_SUBTYPE,                         },
    {"vec_type",           vec_type,           1, DEFAULT_FLAGS,                         },
    {"vec_to_json",         vec_to_json,          1, DEFAULT_FLAGS | SQLITE_SUBTYPE | SQLITE_RESULT_SUBTYPE, },
    {"vec_add",             vec_add,              2, DEFAULT_FLAGS | SQLITE_SUBTYPE | SQLITE_RESULT_SUBTYPE, },
    {"vec_sub",             vec_sub,              2, DEFAULT_FLAGS | SQLITE_SUBTYPE | SQLITE_RESULT_SUBTYPE, },
    {"vec_slice",           vec_slice,            3, DEFAULT_FLAGS | SQLITE_SUBTYPE | SQLITE_RESULT_SUBTYPE, },
    {"vec_normalize",       vec_normalize,        1, DEFAULT_FLAGS | SQLITE_SUBTYPE | SQLITE_RESULT_SUBTYPE, },
    {"vec_f32",             vec_f32,              1, DEFAULT_FLAGS | SQLITE_SUBTYPE | SQLITE_RESULT_SUBTYPE, },
    {"vec_bit",             vec_bit,              1, DEFAULT_FLAGS | SQLITE_SUBTYPE | SQLITE_RESULT_SUBTYPE, },
    {"vec_int8",            vec_int8,             1, DEFAULT_FLAGS | SQLITE_SUBTYPE | SQLITE_RESULT_SUBTYPE, },
    {"vec_quantize_int8",     vec_quantize_int8,      2, DEFAULT_FLAGS | SQLITE_SUBTYPE | SQLITE_RESULT_SUBTYPE, },
    {"vec_quantize_binary", vec_quantize_binary,  1, DEFAULT_FLAGS | SQLITE_SUBTYPE | SQLITE_RESULT_SUBTYPE, },
      // clang-format on
  };

  static struct {
    char *name;
    const sqlite3_module *module;
    void *p;
    void (*xDestroy)(void *);
  } aMod[] = {
      // clang-format off
    {"vec0",          &vec0Module,          NULL, NULL},
    {"vec_each",      &vec_eachModule,      NULL, NULL},
    {"vec_file_each", &vec_file_eachModule, NULL, NULL},
    {"vec_sparse_each", &vec_sparse_eachModule, NULL, NULL},
      // clang-format on
  };

  for (unsigned long i = 0; i < countof(aFunc) && rc == SQLITE_OK; i++) {
    rc = sqlite3_create_function_v2(db, aFunc[i].zFName, aFunc[i].nArg,
                                    aFunc[i].flags, NULL, aFunc[i].xFunc, NULL,
                                    NULL, NULL);
    if (rc != SQLITE_OK) {
      *pzErrMsg = sqlite3_mprintf("Error creating function %s: %s",
                                  aFunc[i].zFName, sqlite3_errmsg(db));
      return rc;
    }
  }

  for (unsigned long i = 0; i < countof(aMod) && rc == SQLITE_OK; i++) {
    rc = sqlite3_create_module_v2(db, aMod[i].name, aMod[i].module, NULL, NULL);
    if (rc != SQLITE_OK) {
      *pzErrMsg = sqlite3_mprintf("Error creating module %s: %s", aMod[i].name,
                                  sqlite3_errmsg(db));
      return rc;
    }
  }

  rc = graph_register(db, pzErrMsg);
  if (rc != SQLITE_OK) return rc;
  return batch_register(db, pzErrMsg);
}


