/**
 * sqlite-vec-batch.c — bounded shared-scan exact KNN batching over vec0 flat
 * vector columns. #include'd into sqlite-vec.c; batch_register() runs from
 * sqlite3_vec_init().
 *
 *   SELECT query_idx, rowid, distance
 *   FROM vec_knn_batch('t', 'emb', :queries_blob_or_json, :k [, :allow_rowids_json]);
 */

#ifndef SQLITE_VEC_BATCH_C
#define SQLITE_VEC_BATCH_C

#define VEC_KNN_BATCH_MAX_QUERIES 64
#define VEC_KNN_BATCH_MAX_K 1024
#define VEC_KNN_BATCH_MAX_RESULTS 8192

enum {
  BATCH_COL_QUERY_IDX = 0,
  BATCH_COL_ROWID = 1,
  BATCH_COL_DISTANCE = 2,
  BATCH_COL_TABLE = 3,
  BATCH_COL_COLUMN = 4,
  BATCH_COL_QUERIES = 5,
  BATCH_COL_K = 6,
  BATCH_COL_ALLOW = 7,
  BATCH_NCOL = 8
};

typedef struct batch_vtab batch_vtab;
struct batch_vtab {
  sqlite3_vtab base;
  sqlite3 *db;
};

typedef struct batch_cursor batch_cursor;
struct batch_cursor {
  sqlite3_vtab_cursor base;
  i64 *q_idx;
  i64 *rowids;
  f32 *dists;
  i64 n;
  i64 i;
};

static int batch_i64_cmp(const void *a, const void *b) {
  i64 va = *(const i64 *)a;
  i64 vb = *(const i64 *)b;
  return (va > vb) - (va < vb);
}

static int batch_i64_contains(const i64 *arr, size_t n, i64 target) {
  size_t lo = 0, hi = n;
  while (lo < hi) {
    size_t mid = lo + (hi - lo) / 2;
    if (arr[mid] < target) lo = mid + 1;
    else if (arr[mid] > target) hi = mid;
    else return 1;
  }
  return 0;
}

static int batch_parse_i64_json_array(const char *z, i64 **out, size_t *out_n) {
  *out = NULL;
  *out_n = 0;
  const char *p = z;
  while (*p == ' ' || *p == '\t' || *p == '\n' || *p == '\r') p++;
  if (*p != '[') return SQLITE_ERROR;
  p++;
  size_t cap = 16, n = 0;
  i64 *arr = sqlite3_malloc64(cap * sizeof(i64));
  if (!arr) return SQLITE_NOMEM;
  while (*p) {
    while (*p == ' ' || *p == '\t' || *p == '\n' || *p == '\r') p++;
    if (*p == ']') {
      p++;
      while (*p == ' ' || *p == '\t' || *p == '\n' || *p == '\r') p++;
      if (*p != '\0') { sqlite3_free(arr); return SQLITE_ERROR; }
      qsort(arr, n, sizeof(i64), batch_i64_cmp);
      *out = arr;
      *out_n = n;
      return SQLITE_OK;
    }
    if (n > 0) {
      if (*p != ',') { sqlite3_free(arr); return SQLITE_ERROR; }
      p++;
      while (*p == ' ' || *p == '\t' || *p == '\n' || *p == '\r') p++;
    }
    char *end = NULL;
    long long val = strtoll(p, &end, 10);
    if (end == p) { sqlite3_free(arr); return SQLITE_ERROR; }
    p = end;
    if (n == cap) {
      cap *= 2;
      i64 *tmp = sqlite3_realloc64(arr, cap * sizeof(i64));
      if (!tmp) { sqlite3_free(arr); return SQLITE_NOMEM; }
      arr = tmp;
    }
    arr[n++] = (i64)val;
  }
  sqlite3_free(arr);
  return SQLITE_ERROR;
}

static int batch_parse_f32_queries_json(const char *z, size_t dims,
                                        u8 **out_buf, i64 *out_b) {
  *out_buf = NULL;
  *out_b = 0;
  const char *p = z;
  while (*p == ' ' || *p == '\t' || *p == '\n' || *p == '\r') p++;
  if (*p != '[') return SQLITE_ERROR;
  p++;
  size_t stride = dims * sizeof(f32);
  u8 *buf = sqlite3_malloc64(VEC_KNN_BATCH_MAX_QUERIES * stride);
  if (!buf) return SQLITE_NOMEM;
  i64 b = 0;
  while (*p) {
    while (*p == ' ' || *p == '\t' || *p == '\n' || *p == '\r') p++;
    if (*p == ']') {
      if (b == 0) { sqlite3_free(buf); return SQLITE_ERROR; }
      *out_buf = buf;
      *out_b = b;
      return SQLITE_OK;
    }
    if (b > 0) {
      if (*p != ',') { sqlite3_free(buf); return SQLITE_ERROR; }
      p++;
      while (*p == ' ' || *p == '\t' || *p == '\n' || *p == '\r') p++;
    }
    if (b >= VEC_KNN_BATCH_MAX_QUERIES || *p != '[') {
      sqlite3_free(buf);
      return SQLITE_ERROR;
    }
    p++;
    f32 *dst = (f32 *)(buf + (size_t)b * stride);
    for (size_t d = 0; d < dims; d++) {
      while (*p == ' ' || *p == '\t' || *p == '\n' || *p == '\r') p++;
      if (d > 0) {
        if (*p != ',') { sqlite3_free(buf); return SQLITE_ERROR; }
        p++;
        while (*p == ' ' || *p == '\t' || *p == '\n' || *p == '\r') p++;
      }
      char *end = NULL;
      double v = strtod(p, &end);
      if (end == p || !isfinite(v)) { sqlite3_free(buf); return SQLITE_ERROR; }
      dst[d] = (f32)v;
      p = end;
    }
    while (*p == ' ' || *p == '\t' || *p == '\n' || *p == '\r') p++;
    if (*p != ']') { sqlite3_free(buf); return SQLITE_ERROR; }
    p++;
    b++;
  }
  sqlite3_free(buf);
  return SQLITE_ERROR;
}

static int batch_resolve_vec0_column(sqlite3 *db, const char *zTable,
                                     const char *zCol,
                                     struct VectorColumnDefinition *outDef,
                                     int *outVecIdx, int *outChunkSize,
                                     char **pzErr) {
  sqlite3_stmt *stmt = NULL;
  int rc = sqlite3_prepare_v2(
      db, "SELECT sql FROM sqlite_schema WHERE type='table' AND name=?1",
      -1, &stmt, NULL);
  if (rc != SQLITE_OK) return rc;
  sqlite3_bind_text(stmt, 1, zTable, -1, SQLITE_STATIC);
  rc = sqlite3_step(stmt);
  if (rc != SQLITE_ROW) {
    sqlite3_finalize(stmt);
    *pzErr = sqlite3_mprintf("vec_knn_batch: table '%s' not found", zTable);
    return SQLITE_ERROR;
  }
  const char *sql = (const char *)sqlite3_column_text(stmt, 0);
  const char *lparen = sql ? strchr(sql, '(') : NULL;
  const char *rparen = sql ? strrchr(sql, ')') : NULL;
  if (!lparen || !rparen || rparen <= lparen) {
    sqlite3_finalize(stmt);
    *pzErr = sqlite3_mprintf("vec_knn_batch: '%s' is not a vec0 table", zTable);
    return SQLITE_ERROR;
  }

  int found = 0, vecIdx = 0;
  int chunkSize = 1024;
  const char *cur = lparen + 1;
  while (cur < rparen) {
    int depth = 0;
    const char *start = cur;
    while (cur < rparen && (*cur != ',' || depth > 0)) {
      if (*cur == '(') depth++;
      else if (*cur == ')' && depth > 0) depth--;
      cur++;
    }
    struct VectorColumnDefinition def;
    memset(&def, 0, sizeof(def));
    if (vec0_parse_vector_column(start, (int)(cur - start), &def) == SQLITE_OK) {
      if ((size_t)def.name_length == strlen(zCol) &&
          sqlite3_strnicmp(def.name, zCol, def.name_length) == 0) {
        *outDef = def;
        *outVecIdx = vecIdx;
        found = 1;
      } else {
        sqlite3_free(def.name);
      }
      vecIdx++;
    } else {
      const char *s = start;
      while (s < cur && (*s == ' ' || *s == '\t' || *s == '\n' || *s == '\r')) s++;
      if ((size_t)(cur - s) > 10 && sqlite3_strnicmp(s, "chunk_size", 10) == 0) {
        const char *eq = s + 10;
        while (eq < cur && (*eq == ' ' || *eq == '\t')) eq++;
        if (eq < cur && *eq == '=') {
          int cs = atoi(eq + 1);
          if (cs > 0) chunkSize = cs;
        }
      }
    }
    if (cur < rparen && *cur == ',') cur++;
  }
  sqlite3_finalize(stmt);
  if (!found) {
    *pzErr = sqlite3_mprintf("vec_knn_batch: vector column '%s.%s' not found", zTable, zCol);
    return SQLITE_ERROR;
  }
  if (outDef->index_type != VEC0_INDEX_TYPE_FLAT) {
    sqlite3_free(outDef->name);
    *pzErr = sqlite3_mprintf("vec_knn_batch: only flat vector columns are supported");
    return SQLITE_ERROR;
  }
  *outChunkSize = chunkSize;
  return SQLITE_OK;
}

static int batchConnect(sqlite3 *db, void *pAux, int argc,
                        const char *const *argv, sqlite3_vtab **ppVtab,
                        char **pzErr) {
  UNUSED_PARAMETER(pAux); UNUSED_PARAMETER(argc);
  UNUSED_PARAMETER(argv); UNUSED_PARAMETER(pzErr);
  int rc = sqlite3_declare_vtab(
      db,
      "CREATE TABLE x(query_idx, rowid, distance, table_name hidden,"
      " column_name hidden, queries hidden, k hidden, allow_rowids hidden)");
  if (rc != SQLITE_OK) return rc;
  batch_vtab *p = sqlite3_malloc(sizeof(*p));
  if (!p) return SQLITE_NOMEM;
  memset(p, 0, sizeof(*p));
  p->db = db;
  *ppVtab = &p->base;
  return SQLITE_OK;
}

static int batchDisconnect(sqlite3_vtab *pVtab) {
  sqlite3_free(pVtab);
  return SQLITE_OK;
}

static int batchOpen(sqlite3_vtab *p, sqlite3_vtab_cursor **ppCursor) {
  UNUSED_PARAMETER(p);
  batch_cursor *c = sqlite3_malloc(sizeof(*c));
  if (!c) return SQLITE_NOMEM;
  memset(c, 0, sizeof(*c));
  *ppCursor = &c->base;
  return SQLITE_OK;
}

static void batch_cursor_reset(batch_cursor *c) {
  sqlite3_free(c->q_idx);
  sqlite3_free(c->rowids);
  sqlite3_free(c->dists);
  c->q_idx = NULL;
  c->rowids = NULL;
  c->dists = NULL;
  c->n = 0;
  c->i = 0;
}

static int batchClose(sqlite3_vtab_cursor *cur) {
  batch_cursor *c = (batch_cursor *)cur;
  batch_cursor_reset(c);
  sqlite3_free(c);
  return SQLITE_OK;
}

static int batchBestIndex(sqlite3_vtab *pVTab, sqlite3_index_info *info) {
  UNUSED_PARAMETER(pVTab);
  int seen[BATCH_NCOL] = {0};
  int mask = 0;
  for (int i = 0; i < info->nConstraint; i++) {
    const struct sqlite3_index_constraint *c = &info->aConstraint[i];
    if (c->iColumn < BATCH_COL_TABLE || c->op != SQLITE_INDEX_CONSTRAINT_EQ) continue;
    if (!c->usable) return SQLITE_CONSTRAINT;
    if (seen[c->iColumn]) continue;
    seen[c->iColumn] = i + 1;
    mask |= 1 << c->iColumn;
  }
  int required = (1 << BATCH_COL_TABLE) | (1 << BATCH_COL_COLUMN) |
                 (1 << BATCH_COL_QUERIES) | (1 << BATCH_COL_K);
  if ((mask & required) != required) return SQLITE_CONSTRAINT;
  int argv = 0;
  for (int col = BATCH_COL_TABLE; col < BATCH_NCOL; col++) {
    if (!seen[col]) continue;
    info->aConstraintUsage[seen[col] - 1].argvIndex = ++argv;
    info->aConstraintUsage[seen[col] - 1].omit = 1;
  }
  info->idxNum = mask;
  info->estimatedCost = 500;
  info->estimatedRows = 100;
  return SQLITE_OK;
}

static int batch_candidate_before(f32 a, i64 a_id, f32 b, i64 b_id) {
  // Undefined cosine distances are SQL NULL and rank after every number.
  if (isnan(a)) return isnan(b) && a_id < b_id;
  return isnan(b) || a < b || (a == b && a_id < b_id);
}

static void batch_topk_insert(i64 *rowids, f32 *dists, i64 *used, i64 k,
                              i64 rowid, f32 d) {
  i64 n = *used;
  if (n == k && !batch_candidate_before(d, rowid, dists[n - 1], rowids[n - 1])) {
    return;
  }
  i64 pos = n < k ? (*used)++ : n - 1;
  while (pos > 0 && batch_candidate_before(d, rowid, dists[pos - 1], rowids[pos - 1])) {
    rowids[pos] = rowids[pos - 1];
    dists[pos] = dists[pos - 1];
    pos--;
  }
  rowids[pos] = rowid;
  dists[pos] = d;
}

static int batchFilter(sqlite3_vtab_cursor *cur, int idxNum, const char *idxStr,
                       int argc, sqlite3_value **argv) {
  UNUSED_PARAMETER(idxStr);
  batch_cursor *c = (batch_cursor *)cur;
  batch_vtab *p = (batch_vtab *)cur->pVtab;
  batch_cursor_reset(c);

  sqlite3_value *arg[BATCH_NCOL] = {0};
  int j = 0;
  for (int col = BATCH_COL_TABLE; col < BATCH_NCOL && j < argc; col++) {
    if (idxNum & (1 << col)) arg[col] = argv[j++];
  }
  const char *zTable = (const char *)sqlite3_value_text(arg[BATCH_COL_TABLE]);
  const char *zCol = (const char *)sqlite3_value_text(arg[BATCH_COL_COLUMN]);
  if (!zTable || sqlite3_value_type(arg[BATCH_COL_TABLE]) != SQLITE_TEXT ||
      !zCol || sqlite3_value_type(arg[BATCH_COL_COLUMN]) != SQLITE_TEXT) {
    p->base.zErrMsg = sqlite3_mprintf("vec_knn_batch: table_name and column_name must be text");
    return SQLITE_ERROR;
  }
  if (sqlite3_value_type(arg[BATCH_COL_K]) != SQLITE_INTEGER) {
    p->base.zErrMsg = sqlite3_mprintf("vec_knn_batch: k must be an integer");
    return SQLITE_ERROR;
  }
  i64 k = sqlite3_value_int64(arg[BATCH_COL_K]);
  if (k < 1 || k > VEC_KNN_BATCH_MAX_K) {
    p->base.zErrMsg = sqlite3_mprintf("vec_knn_batch: k must be in [1, %d]", VEC_KNN_BATCH_MAX_K);
    return SQLITE_ERROR;
  }

  struct VectorColumnDefinition colDef;
  int vecIdx = 0, chunkSize = 0;
  char *zErr = NULL;
  int rc = batch_resolve_vec0_column(p->db, zTable, zCol, &colDef, &vecIdx,
                                     &chunkSize, &zErr);
  if (rc != SQLITE_OK) {
    p->base.zErrMsg = zErr;
    return rc == SQLITE_NOMEM ? rc : SQLITE_ERROR;
  }

  size_t stride = vector_column_byte_size(colDef);
  u8 *qBuf = NULL;
  int ownQBuf = 0;
  const u8 *queries = NULL;
  i64 bCount = 0;
  int qType = sqlite3_value_type(arg[BATCH_COL_QUERIES]);
  if (qType == SQLITE_BLOB) {
    int nBytes = sqlite3_value_bytes(arg[BATCH_COL_QUERIES]);
    if (nBytes <= 0 || (size_t)nBytes % stride != 0) {
      p->base.zErrMsg = sqlite3_mprintf("vec_knn_batch: queries blob size must be a positive multiple of %zu", stride);
      return SQLITE_ERROR;
    }
    bCount = (i64)((size_t)nBytes / stride);
    queries = (const u8 *)sqlite3_value_blob(arg[BATCH_COL_QUERIES]);
  } else if (qType == SQLITE_TEXT &&
             colDef.element_type == SQLITE_VEC_ELEMENT_TYPE_FLOAT32) {
    const char *zQ = (const char *)sqlite3_value_text(arg[BATCH_COL_QUERIES]);
    if (!zQ || batch_parse_f32_queries_json(zQ, colDef.dimensions, &qBuf, &bCount) != SQLITE_OK) {
      p->base.zErrMsg = sqlite3_mprintf("vec_knn_batch: invalid JSON queries array");
      return SQLITE_ERROR;
    }
    ownQBuf = 1;
    queries = qBuf;
  } else {
    p->base.zErrMsg = sqlite3_mprintf("vec_knn_batch: queries must be a packed BLOB or float32 JSON array");
    return SQLITE_ERROR;
  }

  if (bCount < 1 || bCount > VEC_KNN_BATCH_MAX_QUERIES ||
      bCount * k > VEC_KNN_BATCH_MAX_RESULTS) {
    if (ownQBuf) sqlite3_free(qBuf);
    p->base.zErrMsg = sqlite3_mprintf(
        "vec_knn_batch: batch size %lld and total results %lld exceed limits (%d queries, %d results)",
        bCount, bCount * k, VEC_KNN_BATCH_MAX_QUERIES, VEC_KNN_BATCH_MAX_RESULTS);
    return SQLITE_ERROR;
  }

  i64 *allowRowids = NULL;
  size_t nAllow = 0;
  int hasAllow = 0;
  if (arg[BATCH_COL_ALLOW] && sqlite3_value_type(arg[BATCH_COL_ALLOW]) != SQLITE_NULL) {
    if (sqlite3_value_type(arg[BATCH_COL_ALLOW]) != SQLITE_TEXT) {
      if (ownQBuf) sqlite3_free(qBuf);
      p->base.zErrMsg = sqlite3_mprintf("vec_knn_batch: allow_rowids must be a JSON integer array");
      return SQLITE_ERROR;
    }
    const char *zAllow = (const char *)sqlite3_value_text(arg[BATCH_COL_ALLOW]);
    int arc = batch_parse_i64_json_array(zAllow, &allowRowids, &nAllow);
    if (arc != SQLITE_OK) {
      if (ownQBuf) sqlite3_free(qBuf);
      p->base.zErrMsg = sqlite3_mprintf("vec_knn_batch: invalid allow_rowids JSON array");
      return arc == SQLITE_NOMEM ? arc : SQLITE_ERROR;
    }
    hasAllow = 1;
  }

  i64 *topkRowids = sqlite3_malloc64((size_t)(bCount * k) * sizeof(i64));
  f32 *topkDists = sqlite3_malloc64((size_t)(bCount * k) * sizeof(f32));
  i64 *topkUsed = sqlite3_malloc64((size_t)bCount * sizeof(i64));
  u8 *baseVectors = sqlite3_malloc64((size_t)chunkSize * stride);
  u8 *bm = sqlite3_malloc64((size_t)(chunkSize / 8 + 1));
  sqlite3_stmt *stmtChunks = NULL;
  sqlite3_blob *blobVectors = NULL;
  if (!topkRowids || !topkDists || !topkUsed || !baseVectors || !bm) {
    rc = SQLITE_NOMEM;
    goto cleanup;
  }
  memset(topkUsed, 0, (size_t)bCount * sizeof(i64));

  // vec0 buffers recent vector writes in memory and flushes them when one of
  // its own cursors filters. This scan reads the shadow tables directly, so
  // route one empty lookup through vec0 to keep read-your-writes.
  char *zFlushSql = sqlite3_mprintf("SELECT rowid FROM \"%w\" WHERE rowid = -1", zTable);
  if (!zFlushSql) {
    rc = SQLITE_NOMEM;
    goto cleanup;
  }
  rc = sqlite3_exec(p->db, zFlushSql, NULL, NULL, NULL);
  sqlite3_free(zFlushSql);
  if (rc != SQLITE_OK) {
    p->base.zErrMsg = sqlite3_mprintf("vec_knn_batch: cannot flush pending writes for %s: %s",
                                      zTable, sqlite3_errmsg(p->db));
    goto cleanup;
  }

  char *zVecShadow = sqlite3_mprintf("%s_vector_chunks%02d", zTable, vecIdx);
  char *zChunksSql = sqlite3_mprintf(
      "SELECT rowid, size, validity, rowids FROM \"%w_chunks\"", zTable);
  if (!zVecShadow || !zChunksSql) {
    sqlite3_free(zVecShadow);
    sqlite3_free(zChunksSql);
    rc = SQLITE_NOMEM;
    goto cleanup;
  }
  rc = sqlite3_prepare_v2(p->db, zChunksSql, -1, &stmtChunks, NULL);
  sqlite3_free(zChunksSql);
  if (rc != SQLITE_OK) {
    sqlite3_free(zVecShadow);
    p->base.zErrMsg = sqlite3_mprintf("vec_knn_batch: cannot read %s_chunks", zTable);
    goto cleanup;
  }

  vec0_distance_fn distFn = vec0_distance_resolve(colDef.element_type, colDef.distance_metric);
  while ((rc = sqlite3_step(stmtChunks)) == SQLITE_ROW) {
    i64 chunkId = sqlite3_column_int64(stmtChunks, 0);
    i64 rowCount = sqlite3_column_int64(stmtChunks, 1);
    const u8 *validity = sqlite3_column_blob(stmtChunks, 2);
    const i64 *chunkRowids = (const i64 *)sqlite3_column_blob(stmtChunks, 3);
    if (!validity || !chunkRowids || rowCount <= 0) continue;

    memset(bm, 0, (size_t)(chunkSize / 8 + 1));
    int any = 0;
    for (int i = 0; i < chunkSize; i++) {
      if (!bitmap_get((u8 *)validity, i)) continue;
      if (hasAllow && !batch_i64_contains(allowRowids, nAllow, chunkRowids[i])) continue;
      bitmap_set(bm, i, 1);
      any = 1;
    }
    if (!any) continue;

    rc = sqlite3_blob_open(p->db, "main", zVecShadow, "vectors", chunkId, 0, &blobVectors);
    if (rc != SQLITE_OK) {
      p->base.zErrMsg = sqlite3_mprintf("vec_knn_batch: cannot open vectors blob for chunk %lld", chunkId);
      goto cleanup_shadow;
    }
    rc = vec0_read_vector_chunk(blobVectors, baseVectors, bm, chunkSize, (int)stride, 0);
    sqlite3_blob_close(blobVectors);
    blobVectors = NULL;
    if (rc != SQLITE_OK) goto cleanup_shadow;

    for (int i = 0; i < chunkSize; i++) {
      if (!bitmap_get(bm, i)) continue;
      const u8 *vec = baseVectors + (size_t)i * stride;
      i64 rowid = chunkRowids[i];
      for (i64 q = 0; q < bCount; q++) {
        f32 d = distFn(vec, queries + (size_t)q * stride, &colDef.dimensions);
        batch_topk_insert(topkRowids + q * k, topkDists + q * k, &topkUsed[q], k, rowid, d);
      }
    }
  }
  if (rc != SQLITE_DONE) goto cleanup_shadow;
  rc = SQLITE_OK;

  i64 total = 0;
  for (i64 q = 0; q < bCount; q++) total += topkUsed[q];
  if (total > 0) {
    c->q_idx = sqlite3_malloc64((size_t)total * sizeof(i64));
    c->rowids = sqlite3_malloc64((size_t)total * sizeof(i64));
    c->dists = sqlite3_malloc64((size_t)total * sizeof(f32));
    if (!c->q_idx || !c->rowids || !c->dists) {
      batch_cursor_reset(c);
      rc = SQLITE_NOMEM;
      goto cleanup_shadow;
    }
    i64 out = 0;
    for (i64 q = 0; q < bCount; q++) {
      for (i64 r = 0; r < topkUsed[q]; r++) {
        c->q_idx[out] = q;
        c->rowids[out] = topkRowids[q * k + r];
        c->dists[out] = topkDists[q * k + r];
        out++;
      }
    }
    c->n = total;
  }

cleanup_shadow:
  sqlite3_free(zVecShadow);
cleanup:
  if (blobVectors) sqlite3_blob_close(blobVectors);
  sqlite3_finalize(stmtChunks);
  sqlite3_free(topkRowids);
  sqlite3_free(topkDists);
  sqlite3_free(topkUsed);
  sqlite3_free(baseVectors);
  sqlite3_free(bm);
  sqlite3_free(allowRowids);
  if (ownQBuf) sqlite3_free(qBuf);
  sqlite3_free(colDef.name);
  return rc;
}

static int batchNext(sqlite3_vtab_cursor *cur) {
  ((batch_cursor *)cur)->i++;
  return SQLITE_OK;
}

static int batchEof(sqlite3_vtab_cursor *cur) {
  batch_cursor *c = (batch_cursor *)cur;
  return c->i >= c->n;
}

static int batchRowid(sqlite3_vtab_cursor *cur, sqlite_int64 *pRowid) {
  *pRowid = ((batch_cursor *)cur)->i;
  return SQLITE_OK;
}

static int batchColumn(sqlite3_vtab_cursor *cur, sqlite3_context *ctx, int i) {
  batch_cursor *c = (batch_cursor *)cur;
  if (i == BATCH_COL_QUERY_IDX) sqlite3_result_int64(ctx, c->q_idx[c->i]);
  else if (i == BATCH_COL_ROWID) sqlite3_result_int64(ctx, c->rowids[c->i]);
  else if (i == BATCH_COL_DISTANCE) sqlite3_result_double(ctx, c->dists[c->i]);
  return SQLITE_OK;
}

#if SQLITE_VERSION_NUMBER >= 3044000
#define BATCH_MODULE_TAIL 0, 0
#else
#define BATCH_MODULE_TAIL 0
#endif

static sqlite3_module vec_knn_batchModule = {
  /* iVersion    */ 0,
  /* xCreate     */ 0,
  /* xConnect    */ batchConnect,
  /* xBestIndex  */ batchBestIndex,
  /* xDisconnect */ batchDisconnect,
  /* xDestroy    */ 0,
  /* xOpen       */ batchOpen,
  /* xClose      */ batchClose,
  /* xFilter     */ batchFilter,
  /* xNext       */ batchNext,
  /* xEof        */ batchEof,
  /* xColumn     */ batchColumn,
  /* xRowid      */ batchRowid,
  0, 0, 0, 0, 0, 0, 0, 0, 0, 0, BATCH_MODULE_TAIL
};

static int batch_register(sqlite3 *db, char **pzErrMsg) {
  UNUSED_PARAMETER(pzErrMsg);
  return sqlite3_create_module(db, "vec_knn_batch", &vec_knn_batchModule, NULL);
}

#endif
