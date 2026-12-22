// Private to sqlite-vec.c. Finite binary32 values are integers times 2^-149.
// A difference is below 2^129. Summing 4096 squared differences in units
// of 2^-298 needs at most 568 bits, so 18 base-2^32 limbs suffice.
_Static_assert(sizeof(float) == 4 && FLT_RADIX == 2 && FLT_MANT_DIG == 24 &&
                   FLT_MAX_EXP == 128,
               "exact flat requires binary32");
_Static_assert((-1 >> 1) == -1, "requires arithmetic shift");
typedef struct {
  uint32_t limb[18];
} Exact;
static int exact_decode(const unsigned char *p, int64_t *mant,
                        unsigned *shift) {
  uint32_t u;
  memcpy(&u, p, 4);
  unsigned e = (u >> 23) & 255;
  if (e == 255)
    return 0;
  *mant = (u & 8388607u) | (e ? 8388608u : 0);
  if (u >> 31)
    *mant = -*mant;
  *shift = e ? e - 1 : 0;
  return 1;
}
// Split signed products into base-2^32 digits. At most 3*4096 deposits
// per bin, so even an unnormalized bin fits comfortably in int64_t.
static void exact_deposit(int64_t *bins, int64_t v, unsigned bit) {
  int sign = v < 0 ? -1 : 1;
  uint64_t mag = v < 0 ? (uint64_t)-v : (uint64_t)v;
  unsigned i = bit / 32, r = bit % 32;
  uint64_t lo = mag << r;
  bins[i] += sign * (int64_t)(uint32_t)lo;
  bins[i + 1] += sign * (int64_t)(lo >> 32);
  if (r)
    bins[i + 2] += sign * (int64_t)(mag >> (64 - r));
}
// Squared L2 in units of 2^-298. Compute x²+y²-2xy without floating arithmetic.
static int exact_key(const void *va, const void *vb, size_t d, Exact *out) {
  const unsigned char *a = va, *b = vb;
  int64_t bins[18] = {0};
  if (d > 4096)
    return 0;
  for (size_t i = 0; i < d; i++) {
    int64_t x, y;
    unsigned s, t;
    if (!exact_decode(a + 4 * i, &x, &s) || !exact_decode(b + 4 * i, &y, &t))
      return 0;
    exact_deposit(bins, x * x, s + s);
    exact_deposit(bins, y * y, t + t);
    exact_deposit(bins, -2 * x * y, s + t);
  }
  for (int i = 0; i < 17; i++) {
    out->limb[i] = (uint32_t)bins[i];
    bins[i + 1] += bins[i] >> 32;
  }
  if (bins[17] < 0 || bins[17] > UINT32_MAX)
    return 0;
  out->limb[17] = (uint32_t)bins[17];
  return 1;
}
static double exact_display(const Exact *k) {
  double x = 0;
  for (int i = 17; i >= 0; i--)
    x = x * 4294967296.0 + k->limb[i];
  return sqrt(ldexp(x, -298));
}

typedef struct {
  Exact key;
  i64 id;
  double estimate;
} ExactHit;
// Only prune on qualified macOS ARM64 builds. Reading FPCR once per chunk
// also respects callers that temporarily change the rounding or flush mode.
static int exact_can_prune(void) {
#if VEC_EXACT_ADAPTIVE
  uint64_t mode;
  __asm__ volatile("mrs %0, fpcr" : "=r"(mode));
  return !(mode & ((3UL << 22) | (1UL << 24) | 3UL));
#else
  return 0;
#endif
}
static double exact_estimate(const void *a, const void *b, size_t d) {
  const unsigned char *x = a, *y = b;
  double sum[4] = {0};
  size_t i = 0;
  for (; i + 4 <= d; i += 4) {
    float xx[4], yy[4];
    memcpy(xx, x + i * 4, 16);
    memcpy(yy, y + i * 4, 16);
    for (int j = 0; j < 4; j++) {
      double delta = (double)xx[j] - yy[j];
      sum[j] += delta * delta;
    }
  }
  double total = (sum[0] + sum[1]) + (sum[2] + sum[3]);
  for (; i < d; i++) {
    float xx, yy;
    memcpy(&xx, x + i * 4, 4);
    memcpy(&yy, y + i * 4, 4);
    double delta = (double)xx - yy;
    total += delta * delta;
  }
  return total;
}
static int exact_compare(const void *pa, const void *pb) {
  const ExactHit *a = pa, *b = pb;
  for (int i = 17; i >= 0; i--) {
    if (a->key.limb[i] != b->key.limb[i])
      return a->key.limb[i] > b->key.limb[i] ? 1 : -1;
  }
  return (a->id > b->id) - (a->id < b->id);
}
// Keep the worst retained (key,id) at the root.
static void exact_retain(ExactHit *heap, i64 *count, i64 k, ExactHit value) {
  if (*count < k) {
    i64 i = (*count)++;
    while (i && exact_compare(&value, &heap[(i - 1) / 2]) > 0) {
      heap[i] = heap[(i - 1) / 2];
      i = (i - 1) / 2;
    }
    heap[i] = value;
    return;
  }
  if (exact_compare(&value, heap) >= 0)
    return;
  i64 i = 0;
  while (i * 2 + 1 < k) {
    i64 j = i * 2 + 1;
    if (j + 1 < k && exact_compare(heap + j + 1, heap + j) > 0)
      j++;
    if (exact_compare(&value, heap + j) >= 0)
      break;
    heap[i] = heap[j];
    i = j;
  }
  heap[i] = value;
}
static int exact_scan(ExactHit *heap, i64 *used, i64 k, int slots, u8 *bits,
                      const i64 *ids, const u8 *vectors, const void *query,
                      size_t d) {
  if (d > 4096 || k < 1)
    return SQLITE_ERROR;
  int prune = exact_can_prune();
  for (int i = 0; i < slots; i++) {
    if (!bitmap_get(bits, i))
      continue;
    ExactHit value;
    value.estimate = prune ? exact_estimate(vectors + 4 * i * d, query, d) : 0;
    if (!isfinite(value.estimate))
      return SQLITE_ERROR;
    // Binary32 inputs squared are within the normal binary64 range
    // (except zero). Each nonnegative term traverses at most 1024
    // partial sums plus the tail and reduction. Even with rounding
    // at each operation the relative error is below 2^-40.
    // A strict gap of 2^-38 covers both estimates and the product rounding.
    if (prune && *used == k &&
        value.estimate > heap[0].estimate * (1.0 + 0x1p-38))
      continue;
    memcpy(&value.id, (const u8 *)ids + sizeof(i64) * i, sizeof(i64));
    if (!exact_key(vectors + 4 * i * d, query, d, &value.key))
      return SQLITE_ERROR;
    exact_retain(heap, used, k, value);
  }
  return SQLITE_OK;
}

static int exact_finish(ExactHit *heap, i64 used, i64 *ids, f32 *distances) {
  qsort(heap, used, sizeof(*heap), exact_compare);
  for (i64 i = 0; i < used; i++) {
    double shown = exact_display(&heap[i].key);
    if (shown > FLT_MAX)
      return SQLITE_ERROR;
    ids[i] = heap[i].id;
    distances[i] = (float)shown;
  }
  return SQLITE_OK;
}
