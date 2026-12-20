// Included by sqlite-vec.c when SQLITE_VEC_ENABLE_REDUCE is set.
typedef struct {
  sqlite3_int64 id, right, cost;
} VecPair;

typedef struct {
  VecPair *rows;
  unsigned char *counts;
  int groups, k, failed;
} VecPairs;

// Each group stays sorted by (cost, id). At most k-1 other selected
// groups can occupy the k distinct right keys retained here.
static void vecPairsOffer(VecPair *rows, unsigned char *count, int k, VecPair x) {
  int n = *count, pos = 0;
  while (pos < n && (rows[pos].cost < x.cost ||
         (rows[pos].cost == x.cost && rows[pos].id <= x.id))) {
    if (rows[pos].right == x.right) return;
    pos++;
  }
  if (pos == k) return;
  int end = pos;
  while (end < n && rows[end].right != x.right) end++;
  if (end == k) end--;
  else if (end == n) (*count)++;
  memmove(rows + pos + 1, rows + pos, (end - pos) * sizeof(*rows));
  rows[pos] = x;
}

static int vecPairsCost(sqlite3_value *v, sqlite3_int64 *cost) {
  if (sqlite3_value_type(v) == SQLITE_INTEGER) {
    *cost = sqlite3_value_int64(v);
    return *cost >= 0;
  }
  if (sqlite3_value_type(v) != SQLITE_FLOAT) return 0;
  double d = sqlite3_value_double(v);
  if (!(d >= 0 && d < 9223372036854775808.0)) return 0;
  *cost = (sqlite3_int64)d;
  return (double)*cost == d;
}

static int vecPairsTypes(int argc, sqlite3_value **v) {
  for (int i = 0; i < argc; i++) {
    if (i != 3 && sqlite3_value_type(v[i]) != SQLITE_INTEGER) return 0;
  }
  return 1;
}

static void vecPairsStep(sqlite3_context *ctx, int argc, sqlite3_value **v) {
  VecPairs *s = sqlite3_aggregate_context(ctx, sizeof(*s));
  if (!s) {
    sqlite3_result_error_nomem(ctx);
    return;
  }
  VecPair x;
  if (!vecPairsTypes(argc, v)) goto invalid;
  sqlite3_int64 a = sqlite3_value_int64(v[1]);
  sqlite3_int64 groups = sqlite3_value_int64(v[4]);
  sqlite3_int64 k = sqlite3_value_int64(v[5]);
  if (groups < 1 || groups > 4096 || a < 0 || a >= groups ||
      k < 1 || k > 64 || !vecPairsCost(v[3], &x.cost)) goto invalid;
  if (!s->rows) {
    s->groups = (int)groups;
    s->k = (int)k;
    s->rows = sqlite3_malloc64(groups * (k * sizeof(VecPair) + 1));
    if (!s->rows) {
      s->failed = 1;
      sqlite3_result_error_nomem(ctx);
      return;
    }
    s->counts = (unsigned char *)(s->rows + groups * k);
    memset(s->counts, 0, groups);
  }
  if (groups != s->groups || k != s->k) goto invalid;
  x.id = sqlite3_value_int64(v[0]);
  x.right = sqlite3_value_int64(v[2]);
  vecPairsOffer(s->rows + a * k, s->counts + a, s->k, x);
  return;
invalid:
  s->failed = 1;
  sqlite3_result_error(ctx, "Invalid vec_reduce_pairs key, cost, group count or k", -1);
}

static void vecPairsFinal(sqlite3_context *ctx) {
  VecPairs *s = sqlite3_aggregate_context(ctx, 0);
  if (!s) {
    sqlite3_result_text(ctx, "[]", 2, SQLITE_STATIC);
    return;
  }
  if (!s->failed) {
    sqlite3_str *out = sqlite3_str_new(sqlite3_context_db_handle(ctx));
    char sep = '[';
    for (int a = 0; a < s->groups; a++) {
      for (int j = 0; j < s->counts[a]; j++) {
        VecPair x = s->rows[a * s->k + j];
        sqlite3_str_appendf(out, "%c[%lld,%d,%lld,%lld]", sep, x.id, a, x.right, x.cost);
        sep = ',';
      }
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
  sqlite3_free(s->rows);
}
