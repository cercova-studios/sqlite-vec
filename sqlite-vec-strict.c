// The caller supplies one row per eligible integer ID.
typedef struct {
  sqlite3_int64 id, d2;
} StrictHit;

typedef struct {
  StrictHit hits[64];
  float query[256];
  int width, k, count, failed;
} StrictState;

// Stored BLOBs lose subtype information. Reject incompatible tags whenever
// present, including on repeated queries whose bytes have not changed.
static int strictFloatBlob(sqlite3_value *v) {
  unsigned int subtype = sqlite3_value_subtype(v);
  return sqlite3_value_type(v) == SQLITE_BLOB &&
         (!subtype || subtype == SQLITE_VEC_ELEMENT_TYPE_FLOAT32);
}

static int strictLoad(sqlite3_value *v, float *out) {
  if (!strictFloatBlob(v)) return 0;
  int bytes = sqlite3_value_bytes(v);
  if (bytes < 4 || bytes > 1024 || bytes % 4) return 0;
  const void *ptr = sqlite3_value_blob(v);
  if (!ptr) return 0;
  memcpy(out, ptr, bytes);
  for (int j = 0; j < bytes / 4; j++) {
    float f = out[j];
    if (!(f >= -1048576 && f <= 1048576) || f != (int)f) return 0;
  }
  return bytes / 4;
}

static int strictInit(StrictState *s, sqlite3_value *query, sqlite3_value *k) {
  if (sqlite3_value_type(k) != SQLITE_INTEGER) return 0;
  sqlite3_int64 n = sqlite3_value_int64(k);
  if (n < 1 || n > 64) return 0;
  if (s->width) {
    return n == s->k && strictFloatBlob(query) &&
           sqlite3_value_bytes(query) == s->width * 4 &&
           sqlite3_value_blob(query) &&
           !memcmp(s->query, sqlite3_value_blob(query), s->width * 4);
  }
  s->k = (int)n;
  s->width = strictLoad(query, s->query);
  return s->width > 0;
}

static void strictOffer(StrictState *s, StrictHit h) {
  int pos = 0;
  while (pos < s->count) {
    StrictHit prev = s->hits[pos];
    if (prev.d2 > h.d2 || (prev.d2 == h.d2 && prev.id > h.id)) break;
    pos++;
  }
  if (pos == s->k) return;
  if (s->count < s->k) s->count++;
  for (int i = s->count - 1; i > pos; i--) s->hits[i] = s->hits[i - 1];
  s->hits[pos] = h;
}

static void strictStep(sqlite3_context *ctx, int argc, sqlite3_value **v) {
  (void)argc;
  StrictState *s = sqlite3_aggregate_context(ctx, sizeof(*s));
  if (!s) {
    sqlite3_result_error_nomem(ctx);
    return;
  }
  float row[256];
  if (sqlite3_value_type(v[0]) != SQLITE_INTEGER ||
      !strictInit(s, v[2], v[3]) || strictLoad(v[1], row) != s->width) {
    s->failed = 1;
    sqlite3_result_error(ctx, "Invalid or inconsistent strict KNN arguments", -1);
    return;
  }
  StrictHit h = {sqlite3_value_int64(v[0]), 0};
  // Max squared sum is 256 * (2^21)^2 = 2^50.
  for (int j = 0; j < s->width; j++) {
    sqlite3_int64 delta = (sqlite3_int64)row[j] - (sqlite3_int64)s->query[j];
    h.d2 += delta * delta;
  }
  strictOffer(s, h);
}

static void strictFinal(sqlite3_context *ctx) {
  StrictState *s = sqlite3_aggregate_context(ctx, 0);
  if (!s) {
    sqlite3_result_text(ctx, "[]", 2, SQLITE_STATIC);
    return;
  }
  if (s->failed) return;
  sqlite3_str *out = sqlite3_str_new(sqlite3_context_db_handle(ctx));
  for (int i = 0; i < s->count; i++) {
    sqlite3_str_appendf(out, "%c[%lld,%lld]", i ? ',' : '[', s->hits[i].id,
                        s->hits[i].d2);
  }
  sqlite3_str_appendchar(out, 1, ']');
  int rc = sqlite3_str_errcode(out);
  char *text = sqlite3_str_finish(out);
  if (rc != SQLITE_OK || !text) {
    sqlite3_free(text);
    sqlite3_result_error_code(ctx, rc == SQLITE_OK ? SQLITE_NOMEM : rc);
  } else {
    sqlite3_result_text(ctx, text, -1, sqlite3_free);
  }
}
