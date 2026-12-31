// Include the core so tests use its actual internal types and definitions.
#include "../sqlite-vec.c"
#include <stdio.h>
#include <string.h>
#include <assert.h>
#include <math.h>

#ifdef NDEBUG
#error "Unit tests require assertions"
#endif

// Tests vec0_token_next(), the low-level tokenizer that extracts the next
// token from a raw char range. Covers every token type (identifier, digit,
// brackets, plus, equals), whitespace skipping, EOF on empty/whitespace-only
// input, error on unrecognised characters, and boundary behaviour where
// identifiers and digits stop at the next non-matching character.
void test_vec0_token_next() {
  printf("Starting %s...\n", __func__);
  struct Vec0Token token;
  int rc;
  char *input;

  // Single-character tokens
  input = "+";
  rc = vec0_token_next(input, input + 1, &token);
  assert(rc == VEC0_TOKEN_RESULT_SOME);
  assert(token.token_type == TOKEN_TYPE_PLUS);

  input = "[";
  rc = vec0_token_next(input, input + 1, &token);
  assert(rc == VEC0_TOKEN_RESULT_SOME);
  assert(token.token_type == TOKEN_TYPE_LBRACKET);

  input = "]";
  rc = vec0_token_next(input, input + 1, &token);
  assert(rc == VEC0_TOKEN_RESULT_SOME);
  assert(token.token_type == TOKEN_TYPE_RBRACKET);

  input = "=";
  rc = vec0_token_next(input, input + 1, &token);
  assert(rc == VEC0_TOKEN_RESULT_SOME);
  assert(token.token_type == TOKEN_TYPE_EQ);

  // Identifier
  input = "hello";
  rc = vec0_token_next(input, input + 5, &token);
  assert(rc == VEC0_TOKEN_RESULT_SOME);
  assert(token.token_type == TOKEN_TYPE_IDENTIFIER);
  assert(token.start == input);
  assert(token.end == input + 5);

  // Identifier with underscores and digits
  input = "col_1a";
  rc = vec0_token_next(input, input + 6, &token);
  assert(rc == VEC0_TOKEN_RESULT_SOME);
  assert(token.token_type == TOKEN_TYPE_IDENTIFIER);
  assert(token.end - token.start == 6);

  // Digit sequence
  input = "1234";
  rc = vec0_token_next(input, input + 4, &token);
  assert(rc == VEC0_TOKEN_RESULT_SOME);
  assert(token.token_type == TOKEN_TYPE_DIGIT);
  assert(token.start == input);
  assert(token.end == input + 4);

  // Leading whitespace is skipped
  input = "  abc";
  rc = vec0_token_next(input, input + 5, &token);
  assert(rc == VEC0_TOKEN_RESULT_SOME);
  assert(token.token_type == TOKEN_TYPE_IDENTIFIER);
  assert(token.end - token.start == 3);

  // Tab/newline whitespace
  input = "\t\n\r X";
  rc = vec0_token_next(input, input + 5, &token);
  assert(rc == VEC0_TOKEN_RESULT_SOME);
  assert(token.token_type == TOKEN_TYPE_IDENTIFIER);

  // Empty input
  input = "";
  rc = vec0_token_next(input, input, &token);
  assert(rc == VEC0_TOKEN_RESULT_EOF);

  // Only whitespace
  input = "   ";
  rc = vec0_token_next(input, input + 3, &token);
  assert(rc == VEC0_TOKEN_RESULT_EOF);

  // Unrecognized character
  input = "@";
  rc = vec0_token_next(input, input + 1, &token);
  assert(rc == VEC0_TOKEN_RESULT_ERROR);

  input = "!";
  rc = vec0_token_next(input, input + 1, &token);
  assert(rc == VEC0_TOKEN_RESULT_ERROR);

  // Identifier stops at bracket
  input = "foo[";
  rc = vec0_token_next(input, input + 4, &token);
  assert(rc == VEC0_TOKEN_RESULT_SOME);
  assert(token.token_type == TOKEN_TYPE_IDENTIFIER);
  assert(token.end - token.start == 3);

  // Digit stops at non-digit
  input = "42abc";
  rc = vec0_token_next(input, input + 5, &token);
  assert(rc == VEC0_TOKEN_RESULT_SOME);
  assert(token.token_type == TOKEN_TYPE_DIGIT);
  assert(token.end - token.start == 2);

  // Left paren
  input = "(";
  rc = vec0_token_next(input, input + 1, &token);
  assert(rc == VEC0_TOKEN_RESULT_SOME);
  assert(token.token_type == TOKEN_TYPE_LPAREN);

  // Right paren
  input = ")";
  rc = vec0_token_next(input, input + 1, &token);
  assert(rc == VEC0_TOKEN_RESULT_SOME);
  assert(token.token_type == TOKEN_TYPE_RPAREN);

  // Comma
  input = ",";
  rc = vec0_token_next(input, input + 1, &token);
  assert(rc == VEC0_TOKEN_RESULT_SOME);
  assert(token.token_type == TOKEN_TYPE_COMMA);

  printf("  All vec0_token_next tests passed.\n");
}

// Tests Vec0Scanner, the stateful wrapper around vec0_token_next() that
// tracks position and yields successive tokens. Verifies correct tokenisation
// of full sequences like "abc float[128]" and "key=value", empty input,
// whitespace-heavy input, and expressions with operators ("a+b").
void test_vec0_scanner() {
  printf("Starting %s...\n", __func__);
  struct Vec0Scanner scanner;
  struct Vec0Token token;
  int rc;

  // Scan "abc float[128]"
  {
    const char *input = "abc float[128]";
    vec0_scanner_init(&scanner, input, (int)strlen(input));

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_IDENTIFIER);
    assert(token.end - token.start == 3);
    assert(strncmp(token.start, "abc", 3) == 0);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_IDENTIFIER);
    assert(token.end - token.start == 5);
    assert(strncmp(token.start, "float", 5) == 0);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_LBRACKET);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_DIGIT);
    assert(strncmp(token.start, "128", 3) == 0);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_RBRACKET);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_EOF);
  }

  // Scan "key=value"
  {
    const char *input = "key=value";
    vec0_scanner_init(&scanner, input, (int)strlen(input));

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_IDENTIFIER);
    assert(strncmp(token.start, "key", 3) == 0);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_EQ);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_IDENTIFIER);
    assert(strncmp(token.start, "value", 5) == 0);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_EOF);
  }

  // Scan empty string
  {
    const char *input = "";
    vec0_scanner_init(&scanner, input, 0);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_EOF);
  }

  // Scan with lots of whitespace
  {
    const char *input = "  a   b  ";
    vec0_scanner_init(&scanner, input, (int)strlen(input));

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_IDENTIFIER);
    assert(token.end - token.start == 1);
    assert(*token.start == 'a');

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_IDENTIFIER);
    assert(token.end - token.start == 1);
    assert(*token.start == 'b');

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_EOF);
  }

  // Scan "a+b"
  {
    const char *input = "a+b";
    vec0_scanner_init(&scanner, input, (int)strlen(input));

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_IDENTIFIER);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_PLUS);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_IDENTIFIER);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_EOF);
  }

  // Scan "diskann(k=v, k2=v2)"
  {
    const char *input = "diskann(k=v, k2=v2)";
    vec0_scanner_init(&scanner, input, (int)strlen(input));

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_IDENTIFIER);
    assert(strncmp(token.start, "diskann", 7) == 0);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_LPAREN);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_IDENTIFIER);
    assert(strncmp(token.start, "k", 1) == 0);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_EQ);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_IDENTIFIER);
    assert(strncmp(token.start, "v", 1) == 0);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_COMMA);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_IDENTIFIER);
    assert(strncmp(token.start, "k2", 2) == 0);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_EQ);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_IDENTIFIER);
    assert(strncmp(token.start, "v2", 2) == 0);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_SOME);
    assert(token.token_type == TOKEN_TYPE_RPAREN);

    rc = vec0_scanner_next(&scanner, &token);
    assert(rc == VEC0_TOKEN_RESULT_EOF);
  }

  printf("  All vec0_scanner tests passed.\n");
}

// Tests vec0_parse_vector_column(), which parses a vec0 column definition
// string like "embedding float[768] distance_metric=cosine" into a
// VectorColumnDefinition struct. Covers all element types (float/f32, int8/i8,
// bit), column names with underscores/digits, all distance metrics (L2, L1,
// cosine), the default metric, and error cases: empty input, missing type,
// unknown type, missing dimensions, unknown metric, unknown option key, and
// distance_metric on bit columns.
void test_vec0_parse_vector_column() {
  printf("Starting %s...\n", __func__);
  struct VectorColumnDefinition col;
  int rc;

  // Basic float column
  {
    const char *input = "embedding float[768]";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.name_length == 9);
    assert(strncmp(col.name, "embedding", 9) == 0);
    assert(col.element_type == SQLITE_VEC_ELEMENT_TYPE_FLOAT32);
    assert(col.dimensions == 768);
    assert(col.distance_metric == VEC0_DISTANCE_METRIC_L2);
    sqlite3_free(col.name);
  }

  // f32 alias
  {
    const char *input = "v f32[3]";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.element_type == SQLITE_VEC_ELEMENT_TYPE_FLOAT32);
    assert(col.dimensions == 3);
    sqlite3_free(col.name);
  }

  // int8 column
  {
    const char *input = "quantized int8[256]";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.element_type == SQLITE_VEC_ELEMENT_TYPE_INT8);
    assert(col.dimensions == 256);
    assert(col.name_length == 9);
    assert(strncmp(col.name, "quantized", 9) == 0);
    sqlite3_free(col.name);
  }

  // i8 alias
  {
    const char *input = "q i8[64]";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.element_type == SQLITE_VEC_ELEMENT_TYPE_INT8);
    assert(col.dimensions == 64);
    sqlite3_free(col.name);
  }

  // bit column
  {
    const char *input = "bvec bit[1024]";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.element_type == SQLITE_VEC_ELEMENT_TYPE_BIT);
    assert(col.dimensions == 1024);
    sqlite3_free(col.name);
  }

  // Column name with underscores and digits
  {
    const char *input = "col_name_2 float[10]";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.name_length == 10);
    assert(strncmp(col.name, "col_name_2", 10) == 0);
    sqlite3_free(col.name);
  }

  // distance_metric=cosine
  {
    const char *input = "emb float[128] distance_metric=cosine";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.distance_metric == VEC0_DISTANCE_METRIC_COSINE);
    assert(col.dimensions == 128);
    sqlite3_free(col.name);
  }

  // distance_metric=L2 (explicit)
  {
    const char *input = "emb float[128] distance_metric=L2";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.distance_metric == VEC0_DISTANCE_METRIC_L2);
    sqlite3_free(col.name);
  }

  // distance_metric=L1
  {
    const char *input = "emb float[128] distance_metric=l1";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.distance_metric == VEC0_DISTANCE_METRIC_L1);
    sqlite3_free(col.name);
  }

  // SQLITE_EMPTY: empty string
  {
    const char *input = "";
    rc = vec0_parse_vector_column(input, 0, &col);
    assert(rc == SQLITE_EMPTY);
  }

  // SQLITE_EMPTY: non-vector column (text primary key)
  {
    const char *input = "document_id text primary key";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_EMPTY);
  }

  // SQLITE_EMPTY: non-vector column (partition key)
  {
    const char *input = "user_id integer partition key";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_EMPTY);
  }

  // SQLITE_EMPTY: no type (single identifier)
  {
    const char *input = "emb";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_EMPTY);
  }

  // SQLITE_EMPTY: unknown type
  {
    const char *input = "emb double[128]";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_EMPTY);
  }

  // SQLITE_EMPTY: unknown type (unknowntype)
  {
    const char *input = "v unknowntype[128]";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_EMPTY);
  }

  // SQLITE_EMPTY: missing brackets entirely
  {
    const char *input = "emb float";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_EMPTY);
  }

  // Error: zero dimensions
  {
    const char *input = "v float[0]";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Error: empty brackets (no dimensions)
  {
    const char *input = "v float[]";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Error: unknown distance metric
  {
    const char *input = "emb float[128] distance_metric=hamming";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Error: unknown distance metric (foo)
  {
    const char *input = "v float[128] distance_metric=foo";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Error: unknown option key
  {
    const char *input = "emb float[128] foobar=baz";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Error: distance_metric on bit type
  {
    const char *input = "emb bit[64] distance_metric=cosine";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // indexed by flat()
  {
    const char *input = "emb float[768] indexed by flat()";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_FLAT);
    assert(col.dimensions == 768);
    sqlite3_free(col.name);
  }

  // indexed by flat() with distance_metric
  {
    const char *input = "emb float[768] distance_metric=cosine indexed by flat()";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_FLAT);
    assert(col.distance_metric == VEC0_DISTANCE_METRIC_COSINE);
    sqlite3_free(col.name);
  }

  // indexed by flat() on int8
  {
    const char *input = "emb int8[256] indexed by flat()";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_FLAT);
    assert(col.element_type == SQLITE_VEC_ELEMENT_TYPE_INT8);
    sqlite3_free(col.name);
  }

  // indexed by flat() on bit
  {
    const char *input = "emb bit[64] indexed by flat()";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_FLAT);
    assert(col.element_type == SQLITE_VEC_ELEMENT_TYPE_BIT);
    sqlite3_free(col.name);
  }

  // default index_type is FLAT
  {
    const char *input = "emb float[768]";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_FLAT);
    sqlite3_free(col.name);
  }

  // Error: indexed by (missing type name)
  {
    const char *input = "emb float[768] indexed by";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Error: indexed by unknown()
  {
    const char *input = "emb float[768] indexed by unknown()";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Error: indexed by flat (missing parens)
  {
    const char *input = "emb float[768] indexed by flat";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Error: indexed flat() (missing "by")
  {
    const char *input = "emb float[768] indexed flat()";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  // IVF: indexed by ivf() — defaults
  {
    const char *input = "v float[4] indexed by ivf()";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_IVF);
    assert(col.dimensions == 4);
    assert(col.index_type == VEC0_INDEX_TYPE_IVF);
    assert(col.ivf.nlist == 128);  // default
    assert(col.ivf.nprobe == 10);  // default
    sqlite3_free(col.name);
  }

  // IVF: indexed by ivf(nlist=8) — nprobe auto-clamped to 8
  {
    const char *input = "v float[4] indexed by ivf(nlist=8)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_IVF);
    assert(col.index_type == VEC0_INDEX_TYPE_IVF);
    assert(col.ivf.nlist == 8);
    assert(col.ivf.nprobe == 8);  // clamped from default 10
    sqlite3_free(col.name);
  }

  // IVF: indexed by ivf(nlist=64, nprobe=8)
  {
    const char *input = "v float[4] indexed by ivf(nlist=64, nprobe=8)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_IVF);
    assert(col.ivf.nlist == 64);
    assert(col.ivf.nprobe == 8);
    sqlite3_free(col.name);
  }

  // IVF: with distance_metric before indexed by
  {
    const char *input = "v float[4] distance_metric=cosine indexed by ivf(nlist=16)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_IVF);
    assert(col.distance_metric == VEC0_DISTANCE_METRIC_COSINE);
    assert(col.index_type == VEC0_INDEX_TYPE_IVF);
    assert(col.ivf.nlist == 16);
    sqlite3_free(col.name);
  }

  // IVF: nlist=0 (deferred)
  {
    const char *input = "v float[4] indexed by ivf(nlist=0)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.ivf.nlist == 0);
    sqlite3_free(col.name);
  }

  // IVF error: nprobe > nlist
  {
    const char *input = "v float[4] indexed by ivf(nlist=4, nprobe=10)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // IVF error: unknown key
  {
    const char *input = "v float[4] indexed by ivf(bogus=1)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // IVF error: unknown index type
  {
    const char *input = "v float[4] indexed by unknown_index()";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Not IVF: no ivf config
  {
    const char *input = "v float[4]";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_FLAT);
    sqlite3_free(col.name);
  }

  // IVF: quantizer=binary
  {
    const char *input = "v float[768] indexed by ivf(nlist=128, quantizer=binary)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_IVF);
    assert(col.ivf.nlist == 128);
    assert(col.ivf.quantizer == VEC0_IVF_QUANTIZER_BINARY);
    assert(col.ivf.oversample == 1);
    sqlite3_free(col.name);
  }

  // IVF: quantizer=int8
  {
    const char *input = "v float[768] indexed by ivf(nlist=64, quantizer=int8)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.ivf.quantizer == VEC0_IVF_QUANTIZER_INT8);
    sqlite3_free(col.name);
  }

  // IVF: quantizer=none (explicit)
  {
    const char *input = "v float[768] indexed by ivf(quantizer=none)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.ivf.quantizer == VEC0_IVF_QUANTIZER_NONE);
    sqlite3_free(col.name);
  }

  // IVF: oversample=10 with quantizer
  {
    const char *input = "v float[768] indexed by ivf(nlist=128, quantizer=binary, oversample=10)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.ivf.quantizer == VEC0_IVF_QUANTIZER_BINARY);
    assert(col.ivf.oversample == 10);
    assert(col.ivf.nlist == 128);
    sqlite3_free(col.name);
  }

  // IVF: all params
  {
    const char *input = "v float[768] distance_metric=cosine indexed by ivf(nlist=256, nprobe=16, quantizer=int8, oversample=4)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.distance_metric == VEC0_DISTANCE_METRIC_COSINE);
    assert(col.ivf.nlist == 256);
    assert(col.ivf.nprobe == 16);
    assert(col.ivf.quantizer == VEC0_IVF_QUANTIZER_INT8);
    assert(col.ivf.oversample == 4);
    sqlite3_free(col.name);
  }

  // IVF error: oversample > 1 without quantizer
  {
    const char *input = "v float[768] indexed by ivf(oversample=10)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // IVF error: unknown quantizer value
  {
    const char *input = "v float[768] indexed by ivf(quantizer=pq)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // IVF: quantizer with defaults (nlist=128 default, nprobe=10 default)
  {
    const char *input = "v float[768] indexed by ivf(quantizer=binary, oversample=5)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.ivf.nlist == 128);
    assert(col.ivf.nprobe == 10);
    assert(col.ivf.quantizer == VEC0_IVF_QUANTIZER_BINARY);
    assert(col.ivf.oversample == 5);
    sqlite3_free(col.name);
  }
#else
  // When IVF is disabled, parsing "ivf" should fail
  {
    const char *input = "v float[4] indexed by ivf()";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }
#endif /* SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE */

  printf("  All vec0_parse_vector_column tests passed.\n");
}

// Tests vec0_parse_partition_key_definition(), which parses a vec0 partition
// key column definition like "user_id integer partition key". Verifies correct
// parsing of integer and text partition keys, column name extraction, and
// rejection of invalid inputs: empty strings, non-partition-key definitions
// ("primary key"), and misspelled keywords.
void test_vec0_parse_partition_key_definition() {
  printf("Starting %s...\n", __func__);
  typedef struct {
    char * test;
    int expected_rc;
    const char *expected_column_name;
    int expected_column_type;
  } TestCase;

  TestCase suite[] = {
    {"user_id integer partition key", SQLITE_OK, "user_id", SQLITE_INTEGER},
    {"USER_id int partition key", SQLITE_OK, "USER_id", SQLITE_INTEGER},
    {"category text partition key", SQLITE_OK, "category", SQLITE_TEXT},

    {"", SQLITE_EMPTY, "", 0},
    {"document_id text primary key", SQLITE_EMPTY, "", 0},
    {"document_id text partition keyy", SQLITE_EMPTY, "", 0},
  };
  for(int i = 0; i < countof(suite); i++) {
    char * out_column_name;
    int out_column_name_length;
    int out_column_type;
    int rc;
    rc = vec0_parse_partition_key_definition(
      suite[i].test,
      strlen(suite[i].test),
      &out_column_name,
      &out_column_name_length,
      &out_column_type
    );
    assert(rc == suite[i].expected_rc);

    if(rc == SQLITE_OK) {
      assert(out_column_name_length == strlen(suite[i].expected_column_name));
      assert(strncmp(out_column_name, suite[i].expected_column_name, out_column_name_length) == 0);
      assert(out_column_type == suite[i].expected_column_type);
    }

    printf("  Passed: \"%s\"\n", suite[i].test);
  }
}

void test_distance_l2_sqr_float() {
  printf("Starting %s...\n", __func__);
  float d;

  // Identical vectors: distance = 0
  {
    float a[] = {1.0f, 2.0f, 3.0f};
    float b[] = {1.0f, 2.0f, 3.0f};
    d = _test_distance_l2_sqr_float(a, b, 3);
    assert(d == 0.0f);
  }

  // Orthogonal unit vectors: sqrt(1+1) = sqrt(2)
  {
    float a[] = {1.0f, 0.0f, 0.0f};
    float b[] = {0.0f, 1.0f, 0.0f};
    d = _test_distance_l2_sqr_float(a, b, 3);
    assert(fabsf(d - sqrtf(2.0f)) < 1e-6f);
  }

  // Known computation: [1,2,3] vs [4,5,6] = sqrt(9+9+9) = sqrt(27)
  {
    float a[] = {1.0f, 2.0f, 3.0f};
    float b[] = {4.0f, 5.0f, 6.0f};
    d = _test_distance_l2_sqr_float(a, b, 3);
    assert(fabsf(d - sqrtf(27.0f)) < 1e-5f);
  }

  // Single dimension: sqrt(16) = 4.0
  {
    float a[] = {3.0f};
    float b[] = {7.0f};
    d = _test_distance_l2_sqr_float(a, b, 1);
    assert(d == 4.0f);
  }

  // Exercise the 16-element AVX boundary and the NEON tail.
  float ones[33], zeros[33] = {0};
  for (size_t i = 0; i < 33; i++) ones[i] = 1.0f;
  for (size_t dims = 15; dims <= 33; dims++) {
    d = _test_distance_l2_sqr_float(ones, zeros, dims);
    assert(fabsf(d - sqrtf((float)dims)) < 1e-6f);
  }

  printf("  All distance_l2_sqr_float tests passed.\n");
}

void test_distance_cosine_float() {
  printf("Starting %s...\n", __func__);
  float d;

  // Identical direction: distance = 0.0
  {
    float a[] = {1.0f, 0.0f};
    float b[] = {2.0f, 0.0f};
    d = _test_distance_cosine_float(a, b, 2);
    assert(fabsf(d - 0.0f) < 1e-6f);
  }

  // Orthogonal: distance = 1.0
  {
    float a[] = {1.0f, 0.0f};
    float b[] = {0.0f, 1.0f};
    d = _test_distance_cosine_float(a, b, 2);
    assert(fabsf(d - 1.0f) < 1e-6f);
  }

  // Opposite direction: distance = 2.0
  {
    float a[] = {1.0f, 0.0f};
    float b[] = {-1.0f, 0.0f};
    d = _test_distance_cosine_float(a, b, 2);
    assert(fabsf(d - 2.0f) < 1e-6f);
  }

  printf("  All distance_cosine_float tests passed.\n");
}

void test_distance_hamming() {
  printf("Starting %s...\n", __func__);
  float d;

  // Identical bitmaps: distance = 0
  {
    unsigned char a[] = {0xFF};
    unsigned char b[] = {0xFF};
    d = _test_distance_hamming(a, b, 8);
    assert(d == 0.0f);
  }

  // All different: distance = 8
  {
    unsigned char a[] = {0xFF};
    unsigned char b[] = {0x00};
    d = _test_distance_hamming(a, b, 8);
    assert(d == 8.0f);
  }

  // Half different: 0xFF vs 0x0F = 4 bits differ
  {
    unsigned char a[] = {0xFF};
    unsigned char b[] = {0x0F};
    d = _test_distance_hamming(a, b, 8);
    assert(d == 4.0f);
  }

  // Multi-byte: [0xFF, 0x00] vs [0x00, 0xFF] = 16 bits differ
  {
    unsigned char a[] = {0xFF, 0x00};
    unsigned char b[] = {0x00, 0xFF};
    d = _test_distance_hamming(a, b, 16);
    assert(d == 16.0f);
  }

  // Large vector (256 bits = 32 bytes) — exercises NEON path on ARM
  {
    unsigned char a[32];
    unsigned char b[32];
    memset(a, 0xFF, 32);
    memset(b, 0x00, 32);
    d = _test_distance_hamming(a, b, 256);
    assert(d == 256.0f);
  }

  // Large vector (1024 bits = 128 bytes) — exercises 64-byte NEON loop
  {
    unsigned char a[128];
    unsigned char b[128];
    memset(a, 0x00, 128);
    memset(b, 0x00, 128);
    // Set every other byte to 0xFF in a, 0x00 in b -> 8 bits per byte * 64 bytes = 512
    for (int i = 0; i < 128; i += 2) {
      a[i] = 0xFF;
    }
    d = _test_distance_hamming(a, b, 1024);
    assert(d == 512.0f);
  }

  printf("  All distance_hamming tests passed.\n");
}

#if SQLITE_VEC_ENABLE_RESCORE

void test_rescore_quantize_float_to_bit() {
  printf("Starting %s...\n", __func__);
  uint8_t dst[16];

  // All positive -> all bits 1
  {
    float src[8] = {1.0f, 2.0f, 3.0f, 4.0f, 5.0f, 6.0f, 7.0f, 8.0f};
    memset(dst, 0, sizeof(dst));
    _test_rescore_quantize_float_to_bit(src, dst, 8);
    assert(dst[0] == 0xFF);
  }

  // All negative -> all bits 0
  {
    float src[8] = {-1.0f, -2.0f, -3.0f, -4.0f, -5.0f, -6.0f, -7.0f, -8.0f};
    memset(dst, 0xFF, sizeof(dst));
    _test_rescore_quantize_float_to_bit(src, dst, 8);
    assert(dst[0] == 0x00);
  }

  // Alternating positive/negative
  {
    float src[8] = {1.0f, -1.0f, 1.0f, -1.0f, 1.0f, -1.0f, 1.0f, -1.0f};
    _test_rescore_quantize_float_to_bit(src, dst, 8);
    // bits 0,2,4,6 set => 0b01010101 = 0x55
    assert(dst[0] == 0x55);
  }

  // Zero values -> bit is set (>= 0.0f)
  {
    float src[8] = {0.0f, 0.0f, 0.0f, 0.0f, 0.0f, 0.0f, 0.0f, 0.0f};
    _test_rescore_quantize_float_to_bit(src, dst, 8);
    assert(dst[0] == 0xFF);
  }

  // 128 dimensions -> 16 bytes output
  {
    float src[128];
    for (int i = 0; i < 128; i++) src[i] = (i % 2 == 0) ? 1.0f : -1.0f;
    memset(dst, 0, 16);
    _test_rescore_quantize_float_to_bit(src, dst, 128);
    // Even indices set: bits 0,2,4,6 in each byte => 0x55
    for (int i = 0; i < 16; i++) {
      assert(dst[i] == 0x55);
    }
  }

  printf("  All rescore_quantize_float_to_bit tests passed.\n");
}

void test_rescore_quantize_float_to_int8() {
  printf("Starting %s...\n", __func__);
  int8_t dst[256];

  // Uniform values above 1 clamp to the upper bound.
  {
    float src[8] = {5.0f, 5.0f, 5.0f, 5.0f, 5.0f, 5.0f, 5.0f, 5.0f};
    _test_rescore_quantize_float_to_int8(src, dst, 8);
    for (int i = 0; i < 8; i++) {
      assert(dst[i] == 127);
    }
  }

  // Zero maps to zero; the upper endpoint permits float rounding.
  {
    float src[2] = {0.0f, 1.0f};
    _test_rescore_quantize_float_to_int8(src, dst, 2);
    assert(dst[0] == 0);
    assert(dst[1] >= 126 && dst[1] <= 127);
  }

  // The lower endpoint maps to -128, independently of the vector range.
  {
    float src[2] = {-1.0f, 0.0f};
    _test_rescore_quantize_float_to_int8(src, dst, 2);
    assert(dst[0] == -128);
    assert(dst[1] == 0);
  }

  // A single value above 1 also clamps to the upper bound.
  {
    float src[1] = {42.0f};
    _test_rescore_quantize_float_to_int8(src, dst, 1);
    assert(dst[0] == 127);
  }

  // Verify range: all outputs in [-128, 127], min near -128, max near 127
  {
    float src[4] = {-100.0f, 0.0f, 100.0f, 50.0f};
    _test_rescore_quantize_float_to_int8(src, dst, 4);
    for (int i = 0; i < 4; i++) {
      assert(dst[i] >= -128 && dst[i] <= 127);
    }
    // Values outside [-1, 1] clamp; zero keeps its fixed mapping.
    assert(dst[0] == -128);
    assert(dst[1] == 0);
    assert(dst[2] == 127);
    assert(dst[3] == 127);
  }

  printf("  All rescore_quantize_float_to_int8 tests passed.\n");
}

void test_rescore_quantized_byte_size() {
  printf("Starting %s...\n", __func__);

  // Bit quantizer: dims/8
  assert(_test_rescore_quantized_byte_size_bit(128) == 16);
  assert(_test_rescore_quantized_byte_size_bit(8) == 1);
  assert(_test_rescore_quantized_byte_size_bit(1024) == 128);

  // Int8 quantizer: dims
  assert(_test_rescore_quantized_byte_size_int8(128) == 128);
  assert(_test_rescore_quantized_byte_size_int8(8) == 8);
  assert(_test_rescore_quantized_byte_size_int8(1024) == 1024);

  printf("  All rescore_quantized_byte_size tests passed.\n");
}

void test_vec0_parse_vector_column_rescore() {
  printf("Starting %s...\n", __func__);
  struct VectorColumnDefinition col;
  int rc;

  // Basic bit quantizer
  {
    const char *input = "emb float[128] indexed by rescore(quantizer=bit)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_RESCORE);
    assert(col.rescore.quantizer_type == VEC0_RESCORE_QUANTIZER_BIT);
    assert(col.rescore.oversample == 8); // default
    assert(col.dimensions == 128);
    sqlite3_free(col.name);
  }

  // Int8 quantizer
  {
    const char *input = "emb float[128] indexed by rescore(quantizer=int8)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_RESCORE);
    assert(col.rescore.quantizer_type == VEC0_RESCORE_QUANTIZER_INT8);
    sqlite3_free(col.name);
  }

  // Bit quantizer with oversample
  {
    const char *input = "emb float[128] indexed by rescore(quantizer=bit, oversample=16)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_RESCORE);
    assert(col.rescore.quantizer_type == VEC0_RESCORE_QUANTIZER_BIT);
    assert(col.rescore.oversample == 16);
    sqlite3_free(col.name);
  }

  // Error: non-float element type
  {
    const char *input = "emb int8[128] indexed by rescore(quantizer=bit)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Error: dims not divisible by 8 for bit quantizer
  {
    const char *input = "emb float[100] indexed by rescore(quantizer=bit)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Error: missing quantizer
  {
    const char *input = "emb float[128] indexed by rescore(oversample=8)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // With distance_metric=cosine
  {
    const char *input = "emb float[128] distance_metric=cosine indexed by rescore(quantizer=int8)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_RESCORE);
    assert(col.distance_metric == VEC0_DISTANCE_METRIC_COSINE);
    assert(col.rescore.quantizer_type == VEC0_RESCORE_QUANTIZER_INT8);
    sqlite3_free(col.name);
  }

  printf("  All vec0_parse_vector_column_rescore tests passed.\n");
}

#endif /* SQLITE_VEC_ENABLE_RESCORE */

#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
void test_ivf_quantize_int8() {
  printf("Starting %s...\n", __func__);

  // Basic values in [-1, 1] range
  {
    float src[] = {0.0f, 1.0f, -1.0f, 0.5f};
    int8_t dst[4];
    ivf_quantize_int8(src, dst, 4);
    assert(dst[0] == 0);
    assert(dst[1] == 127);
    assert(dst[2] == -127);
    assert(dst[3] == 63);  // 0.5 * 127 = 63.5, truncated to 63
  }

  // Clamping: values beyond [-1, 1]
  {
    float src[] = {2.0f, -3.0f, 100.0f, -0.01f};
    int8_t dst[4];
    ivf_quantize_int8(src, dst, 4);
    assert(dst[0] == 127);   // clamped to 1.0
    assert(dst[1] == -127);  // clamped to -1.0
    assert(dst[2] == 127);   // clamped to 1.0
    assert(dst[3] == (int8_t)(-0.01f * 127.0f));
  }

  // Zero vector
  {
    float src[] = {0.0f, 0.0f, 0.0f, 0.0f};
    int8_t dst[4];
    ivf_quantize_int8(src, dst, 4);
    for (int i = 0; i < 4; i++) {
      assert(dst[i] == 0);
    }
  }

  // Negative zero
  {
    float src[] = {-0.0f};
    int8_t dst[1];
    ivf_quantize_int8(src, dst, 1);
    assert(dst[0] == 0);
  }

  // Single element
  {
    float src[] = {0.75f};
    int8_t dst[1];
    ivf_quantize_int8(src, dst, 1);
    assert(dst[0] == (int8_t)(0.75f * 127.0f));
  }

  // Boundary: exactly 1.0 and -1.0
  {
    float src[] = {1.0f, -1.0f};
    int8_t dst[2];
    ivf_quantize_int8(src, dst, 2);
    assert(dst[0] == 127);
    assert(dst[1] == -127);
  }

  printf("  All ivf_quantize_int8 tests passed.\n");
}

void test_ivf_quantize_binary() {
  printf("Starting %s...\n", __func__);

  // Basic sign-bit quantization: positive -> 1, negative/zero -> 0
  {
    float src[] = {1.0f, -1.0f, 0.5f, -0.5f, 0.0f, 0.1f, -0.1f, 2.0f};
    uint8_t dst[1];
    ivf_quantize_binary(src, dst, 8);
    // bit 0: 1.0 > 0 -> 1  (LSB)
    // bit 1: -1.0 -> 0
    // bit 2: 0.5 > 0 -> 1
    // bit 3: -0.5 -> 0
    // bit 4: 0.0 -> 0 (not > 0)
    // bit 5: 0.1 > 0 -> 1
    // bit 6: -0.1 -> 0
    // bit 7: 2.0 > 0 -> 1
    // Expected: bits 0,2,5,7 = 0b10100101 = 0xA5
    assert(dst[0] == 0xA5);
  }

  // All positive
  {
    float src[] = {1.0f, 2.0f, 3.0f, 4.0f, 5.0f, 6.0f, 7.0f, 8.0f};
    uint8_t dst[1];
    ivf_quantize_binary(src, dst, 8);
    assert(dst[0] == 0xFF);
  }

  // All negative
  {
    float src[] = {-1.0f, -2.0f, -3.0f, -4.0f, -5.0f, -6.0f, -7.0f, -8.0f};
    uint8_t dst[1];
    ivf_quantize_binary(src, dst, 8);
    assert(dst[0] == 0x00);
  }

  // All zero (zero is NOT > 0, so all bits should be 0)
  {
    float src[] = {0.0f, 0.0f, 0.0f, 0.0f, 0.0f, 0.0f, 0.0f, 0.0f};
    uint8_t dst[1];
    ivf_quantize_binary(src, dst, 8);
    assert(dst[0] == 0x00);
  }

  // Multi-byte: 16 dimensions -> 2 bytes
  {
    float src[16];
    for (int i = 0; i < 16; i++) src[i] = (i % 2 == 0) ? 1.0f : -1.0f;
    uint8_t dst[2];
    ivf_quantize_binary(src, dst, 16);
    // Even indices are positive: bits 0,2,4,6 in each byte
    // byte 0: bits 0,2,4,6 = 0b01010101 = 0x55
    // byte 1: same pattern = 0x55
    assert(dst[0] == 0x55);
    assert(dst[1] == 0x55);
  }

  // Single byte, only first bit set
  {
    float src[] = {0.1f, -1.0f, -1.0f, -1.0f, -1.0f, -1.0f, -1.0f, -1.0f};
    uint8_t dst[1];
    ivf_quantize_binary(src, dst, 8);
    assert(dst[0] == 0x01);
  }

  printf("  All ivf_quantize_binary tests passed.\n");
}

void test_ivf_config_parsing() {
  printf("Starting %s...\n", __func__);
  struct VectorColumnDefinition col;
  int rc;

  // Default IVF config
  {
    const char *s = "v float[4] indexed by ivf()";
    rc = vec0_parse_vector_column(s, (int)strlen(s), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_IVF);
    assert(col.ivf.nlist == 128);   // default
    assert(col.ivf.nprobe == 10);   // default
    assert(col.ivf.quantizer == 0); // VEC0_IVF_QUANTIZER_NONE
    sqlite3_free(col.name);
  }

  // Custom nlist and nprobe
  {
    const char *s = "v float[4] indexed by ivf(nlist=64, nprobe=8)";
    rc = vec0_parse_vector_column(s, (int)strlen(s), &col);
    assert(rc == SQLITE_OK);
    assert(col.ivf.nlist == 64);
    assert(col.ivf.nprobe == 8);
    sqlite3_free(col.name);
  }

  // nlist=0 (deferred)
  {
    const char *s = "v float[4] indexed by ivf(nlist=0)";
    rc = vec0_parse_vector_column(s, (int)strlen(s), &col);
    assert(rc == SQLITE_OK);
    assert(col.ivf.nlist == 0);
    sqlite3_free(col.name);
  }

  // Quantizer options
  {
    const char *s = "v float[8] indexed by ivf(quantizer=int8)";
    rc = vec0_parse_vector_column(s, (int)strlen(s), &col);
    assert(rc == SQLITE_OK);
    assert(col.ivf.quantizer == VEC0_IVF_QUANTIZER_INT8);
    sqlite3_free(col.name);
  }

  {
    const char *s = "v float[8] indexed by ivf(quantizer=binary)";
    rc = vec0_parse_vector_column(s, (int)strlen(s), &col);
    assert(rc == SQLITE_OK);
    assert(col.ivf.quantizer == VEC0_IVF_QUANTIZER_BINARY);
    sqlite3_free(col.name);
  }

  // nprobe > nlist (explicit) should fail
  {
    const char *s = "v float[4] indexed by ivf(nlist=4, nprobe=10)";
    rc = vec0_parse_vector_column(s, (int)strlen(s), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Unknown key
  {
    const char *s = "v float[4] indexed by ivf(bogus=1)";
    rc = vec0_parse_vector_column(s, (int)strlen(s), &col);
    assert(rc == SQLITE_ERROR);
  }

  // nlist > max (65536) should fail
  {
    const char *s = "v float[4] indexed by ivf(nlist=65537)";
    rc = vec0_parse_vector_column(s, (int)strlen(s), &col);
    assert(rc == SQLITE_ERROR);
  }

  // nlist at max boundary (65536) should succeed
  {
    const char *s = "v float[4] indexed by ivf(nlist=65536)";
    rc = vec0_parse_vector_column(s, (int)strlen(s), &col);
    assert(rc == SQLITE_OK);
    assert(col.ivf.nlist == 65536);
    sqlite3_free(col.name);
  }

  // oversample > 1 without quantization should fail
  {
    const char *s = "v float[4] indexed by ivf(oversample=4)";
    rc = vec0_parse_vector_column(s, (int)strlen(s), &col);
    assert(rc == SQLITE_ERROR);
  }

  // oversample with quantizer should succeed
  {
    const char *s = "v float[8] indexed by ivf(quantizer=int8, oversample=4)";
    rc = vec0_parse_vector_column(s, (int)strlen(s), &col);
    assert(rc == SQLITE_OK);
    assert(col.ivf.oversample == 4);
    assert(col.ivf.quantizer == VEC0_IVF_QUANTIZER_INT8);
    sqlite3_free(col.name);
  }

  // All options combined
  {
    const char *s = "v float[8] indexed by ivf(nlist=32, nprobe=4, quantizer=int8, oversample=2)";
    rc = vec0_parse_vector_column(s, (int)strlen(s), &col);
    assert(rc == SQLITE_OK);
    assert(col.ivf.nlist == 32);
    assert(col.ivf.nprobe == 4);
    assert(col.ivf.quantizer == VEC0_IVF_QUANTIZER_INT8);
    assert(col.ivf.oversample == 2);
    sqlite3_free(col.name);
  }

  printf("  All ivf_config_parsing tests passed.\n");
}
#endif /* SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE */

#if SQLITE_VEC_ENABLE_DISKANN
void test_vec0_parse_vector_column_diskann() {
  printf("Starting %s...\n", __func__);
  struct VectorColumnDefinition col;
  int rc;

  // Existing syntax without INDEXED BY keeps the flat index.
  {
    const char *input = "emb float[128]";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type != VEC0_INDEX_TYPE_DISKANN);
    sqlite3_free(col.name);
  }

  // With distance_metric but no INDEXED BY
  {
    const char *input = "emb float[128] distance_metric=cosine";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type != VEC0_INDEX_TYPE_DISKANN);
    assert(col.distance_metric == VEC0_DISTANCE_METRIC_COSINE);
    sqlite3_free(col.name);
  }

  // Basic binary quantizer
  {
    const char *input = "emb float[128] INDEXED BY diskann(neighbor_quantizer=binary)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_DISKANN);
    assert(col.diskann.quantizer_type == VEC0_DISKANN_QUANTIZER_BINARY);
    assert(col.diskann.n_neighbors == 72);  // default
    assert(col.diskann.search_list_size == 128);  // default
    assert(col.dimensions == 128);
    sqlite3_free(col.name);
  }

  // INT8 quantizer
  {
    const char *input = "v float[64] INDEXED BY diskann(neighbor_quantizer=int8)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_DISKANN);
    assert(col.diskann.quantizer_type == VEC0_DISKANN_QUANTIZER_INT8);
    sqlite3_free(col.name);
  }

  // Custom n_neighbors
  {
    const char *input = "emb float[128] INDEXED BY diskann(neighbor_quantizer=binary, n_neighbors=48)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_DISKANN);
    assert(col.diskann.n_neighbors == 48);
    sqlite3_free(col.name);
  }

  // Custom search_list_size
  {
    const char *input = "emb float[128] INDEXED BY diskann(neighbor_quantizer=binary, search_list_size=256)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.diskann.search_list_size == 256);
    sqlite3_free(col.name);
  }

  // Combined with distance_metric (distance_metric first)
  {
    const char *input = "emb float[128] distance_metric=cosine INDEXED BY diskann(neighbor_quantizer=int8)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.distance_metric == VEC0_DISTANCE_METRIC_COSINE);
    assert(col.index_type == VEC0_INDEX_TYPE_DISKANN);
    assert(col.diskann.quantizer_type == VEC0_DISKANN_QUANTIZER_INT8);
    sqlite3_free(col.name);
  }

  // Error: missing neighbor_quantizer (required)
  {
    const char *input = "emb float[128] INDEXED BY diskann(n_neighbors=72)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Error: empty parens
  {
    const char *input = "emb float[128] INDEXED BY diskann()";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Error: unknown quantizer
  {
    const char *input = "emb float[128] INDEXED BY diskann(neighbor_quantizer=unknown)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Error: bad n_neighbors (not divisible by 8)
  {
    const char *input = "emb float[128] INDEXED BY diskann(neighbor_quantizer=binary, n_neighbors=13)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Error: n_neighbors too large
  {
    const char *input = "emb float[128] INDEXED BY diskann(neighbor_quantizer=binary, n_neighbors=512)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Error: missing BY
  {
    const char *input = "emb float[128] INDEXED diskann(neighbor_quantizer=binary)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Error: unknown algorithm
  {
    const char *input = "emb float[128] INDEXED BY unknown_index(neighbor_quantizer=binary)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Error: unknown option key
  {
    const char *input = "emb float[128] INDEXED BY diskann(neighbor_quantizer=binary, foobar=baz)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Case insensitivity for keywords
  {
    const char *input = "emb float[128] indexed by DISKANN(NEIGHBOR_QUANTIZER=BINARY)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.index_type == VEC0_INDEX_TYPE_DISKANN);
    assert(col.diskann.quantizer_type == VEC0_DISKANN_QUANTIZER_BINARY);
    sqlite3_free(col.name);
  }

  // Split search_list_size: search and insert
  {
    const char *input = "emb float[128] INDEXED BY diskann(neighbor_quantizer=binary, search_list_size_search=256, search_list_size_insert=64)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.diskann.search_list_size == 128);  // default (unified)
    assert(col.diskann.search_list_size_search == 256);
    assert(col.diskann.search_list_size_insert == 64);
    sqlite3_free(col.name);
  }

  // Split search_list_size: only search
  {
    const char *input = "emb float[128] INDEXED BY diskann(neighbor_quantizer=binary, search_list_size_search=200)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_OK);
    assert(col.diskann.search_list_size_search == 200);
    assert(col.diskann.search_list_size_insert == 0);
    sqlite3_free(col.name);
  }

  // Error: cannot mix search_list_size with search_list_size_search
  {
    const char *input = "emb float[128] INDEXED BY diskann(neighbor_quantizer=binary, search_list_size=128, search_list_size_search=256)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  // Error: cannot mix search_list_size with search_list_size_insert
  {
    const char *input = "emb float[128] INDEXED BY diskann(neighbor_quantizer=binary, search_list_size=128, search_list_size_insert=64)";
    rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == SQLITE_ERROR);
  }

  printf("  All vec0_parse_vector_column_diskann tests passed.\n");
}

void test_diskann_validity_bitmap() {
  printf("Starting %s...\n", __func__);

  unsigned char validity[3]; // 24 bits
  memset(validity, 0, sizeof(validity));

  // All initially invalid
  for (int i = 0; i < 24; i++) {
    assert(diskann_validity_get(validity, i) == 0);
  }
  assert(diskann_validity_count(validity, 24) == 0);

  // Set bit 0
  diskann_validity_set(validity, 0, 1);
  assert(diskann_validity_get(validity, 0) == 1);
  assert(diskann_validity_count(validity, 24) == 1);

  // Set bit 7 (last bit of first byte)
  diskann_validity_set(validity, 7, 1);
  assert(diskann_validity_get(validity, 7) == 1);
  assert(diskann_validity_count(validity, 24) == 2);

  // Set bit 8 (first bit of second byte)
  diskann_validity_set(validity, 8, 1);
  assert(diskann_validity_get(validity, 8) == 1);
  assert(diskann_validity_count(validity, 24) == 3);

  // Set bit 23 (last bit)
  diskann_validity_set(validity, 23, 1);
  assert(diskann_validity_get(validity, 23) == 1);
  assert(diskann_validity_count(validity, 24) == 4);

  // Clear bit 0
  diskann_validity_set(validity, 0, 0);
  assert(diskann_validity_get(validity, 0) == 0);
  assert(diskann_validity_count(validity, 24) == 3);

  // Other bits unaffected
  assert(diskann_validity_get(validity, 7) == 1);
  assert(diskann_validity_get(validity, 8) == 1);

  printf("  All diskann_validity_bitmap tests passed.\n");
}

void test_diskann_neighbor_ids() {
  printf("Starting %s...\n", __func__);

  unsigned char ids[8 * 8]; // 8 slots * 8 bytes each
  memset(ids, 0, sizeof(ids));

  // Set and get slot 0
  diskann_neighbor_id_set(ids, 0, 42);
  assert(diskann_neighbor_id_get(ids, 0) == 42);

  // Set and get middle slot
  diskann_neighbor_id_set(ids, 3, 12345);
  assert(diskann_neighbor_id_get(ids, 3) == 12345);

  // Set and get last slot
  diskann_neighbor_id_set(ids, 7, 99999);
  assert(diskann_neighbor_id_get(ids, 7) == 99999);

  // Slot 0 still correct
  assert(diskann_neighbor_id_get(ids, 0) == 42);

  // Large value
  diskann_neighbor_id_set(ids, 1, INT64_MAX);
  assert(diskann_neighbor_id_get(ids, 1) == INT64_MAX);

  printf("  All diskann_neighbor_ids tests passed.\n");
}

void test_diskann_quantize_binary() {
  printf("Starting %s...\n", __func__);

  // 8-dimensional vector: positive values -> 1, negative/zero -> 0
  float src[8] = {1.0f, -1.0f, 0.5f, 0.0f, -0.5f, 0.1f, -0.1f, 100.0f};
  unsigned char out[1]; // 8 bits = 1 byte

  int rc = diskann_quantize_vector(src, 8, VEC0_DISKANN_QUANTIZER_BINARY, out);
  assert(rc == 0);

  // Expected bits (LSB first within each byte):
  // bit 0: 1.0 > 0 -> 1
  // bit 1: -1.0 > 0 -> 0
  // bit 2: 0.5 > 0 -> 1
  // bit 3: 0.0 > 0 -> 0  (not strictly greater)
  // bit 4: -0.5 > 0 -> 0
  // bit 5: 0.1 > 0 -> 1
  // bit 6: -0.1 > 0 -> 0
  // bit 7: 100.0 > 0 -> 1
  // Expected byte: 1 + 0 + 4 + 0 + 0 + 32 + 0 + 128 = 0b10100101 = 0xA5
  assert(out[0] == 0xA5);

  printf("  All diskann_quantize_binary tests passed.\n");
}

void test_diskann_node_init_sizes() {
  printf("Starting %s...\n", __func__);

  unsigned char *validity, *ids, *qvecs;
  int validitySize, idsSize, qvecsSize;

  // 72 neighbors, binary quantizer, 1024 dims
  int rc = diskann_node_init(72, VEC0_DISKANN_QUANTIZER_BINARY, 1024,
      &validity, &validitySize, &ids, &idsSize, &qvecs, &qvecsSize);
  assert(rc == 0);
  assert(validitySize == 9);      // 72/8
  assert(idsSize == 576);         // 72 * 8
  assert(qvecsSize == 9216);      // 72 * (1024/8)

  // All validity bits should be 0
  assert(diskann_validity_count(validity, 72) == 0);

  sqlite3_free(validity);
  sqlite3_free(ids);
  sqlite3_free(qvecs);

  // 8 neighbors, int8 quantizer, 32 dims
  rc = diskann_node_init(8, VEC0_DISKANN_QUANTIZER_INT8, 32,
      &validity, &validitySize, &ids, &idsSize, &qvecs, &qvecsSize);
  assert(rc == 0);
  assert(validitySize == 1);    // 8/8
  assert(idsSize == 64);        // 8 * 8
  assert(qvecsSize == 256);     // 8 * 32

  sqlite3_free(validity);
  sqlite3_free(ids);
  sqlite3_free(qvecs);

  printf("  All diskann_node_init_sizes tests passed.\n");
}

void test_diskann_node_set_clear_neighbor() {
  printf("Starting %s...\n", __func__);

  unsigned char *validity, *ids, *qvecs;
  int validitySize, idsSize, qvecsSize;

  // 8 neighbors, binary quantizer, 16 dims (2 bytes per qvec)
  int rc = diskann_node_init(8, VEC0_DISKANN_QUANTIZER_BINARY, 16,
      &validity, &validitySize, &ids, &idsSize, &qvecs, &qvecsSize);
  assert(rc == 0);

  // Create a test quantized vector (2 bytes)
  unsigned char test_qvec[2] = {0xAB, 0xCD};

  // Set neighbor at slot 3
  diskann_node_set_neighbor(validity, ids, qvecs, 3,
      42, test_qvec, VEC0_DISKANN_QUANTIZER_BINARY, 16);

  // Verify slot 3 is valid
  assert(diskann_validity_get(validity, 3) == 1);
  assert(diskann_validity_count(validity, 8) == 1);

  // Verify rowid
  assert(diskann_neighbor_id_get(ids, 3) == 42);

  // Verify quantized vector
  const unsigned char *read_qvec = diskann_neighbor_qvec_get(
      qvecs, 3, VEC0_DISKANN_QUANTIZER_BINARY, 16);
  assert(read_qvec[0] == 0xAB);
  assert(read_qvec[1] == 0xCD);

  // Clear slot 3
  diskann_node_clear_neighbor(validity, ids, qvecs, 3,
      VEC0_DISKANN_QUANTIZER_BINARY, 16);
  assert(diskann_validity_get(validity, 3) == 0);
  assert(diskann_neighbor_id_get(ids, 3) == 0);
  assert(diskann_validity_count(validity, 8) == 0);

  sqlite3_free(validity);
  sqlite3_free(ids);
  sqlite3_free(qvecs);

  printf("  All diskann_node_set_clear_neighbor tests passed.\n");
}

void test_diskann_prune_select() {
  printf("Starting %s...\n", __func__);

  // Scenario: 5 candidates, sorted by distance to p
  // Candidates: A(0), B(1), C(2), D(3), E(4)
  // p_distances (already sorted): A=1.0, B=2.0, C=3.0, D=4.0, E=5.0
  //
  // Inter-candidate distances (5x5 matrix):
  //       A     B     C     D     E
  // A   0.0   1.5   3.0   4.0   5.0
  // B   1.5   0.0   1.5   3.0   4.0
  // C   3.0   1.5   0.0   1.5   3.0
  // D   4.0   3.0   1.5   0.0   1.5
  // E   5.0   4.0   3.0   1.5   0.0

  float p_distances[5] = {1.0f, 2.0f, 3.0f, 4.0f, 5.0f};
  float inter[25] = {
    0.0f, 1.5f, 3.0f, 4.0f, 5.0f,
    1.5f, 0.0f, 1.5f, 3.0f, 4.0f,
    3.0f, 1.5f, 0.0f, 1.5f, 3.0f,
    4.0f, 3.0f, 1.5f, 0.0f, 1.5f,
    5.0f, 4.0f, 3.0f, 1.5f, 0.0f,
  };
  int selected[5];
  int count;

  // alpha=1.0, R=3: greedy selection
  // Round 1: Pick A (closest). Prune check:
  //   B: 1.0*1.5 <= 2.0? yes -> pruned
  //   C: 1.0*3.0 <= 3.0? yes -> pruned
  //   D: 1.0*4.0 <= 4.0? yes -> pruned
  //   E: 1.0*5.0 <= 5.0? yes -> pruned
  // Result: only A selected
  {
    int rc = diskann_prune_select(inter, p_distances, 5, 1.0f, 3, selected, &count);
    assert(rc == 0);
    assert(count == 1);
    assert(selected[0] == 1); // A
  }

  // alpha=1.5, R=3: diversity-aware
  // Round 1: Pick A. Prune check:
  //   B: 1.5*1.5=2.25 <= 2.0? no -> keep
  //   C: 1.5*3.0=4.5 <= 3.0? no -> keep
  //   D: 1.5*4.0=6.0 <= 4.0? no -> keep
  //   E: 1.5*5.0=7.5 <= 5.0? no -> keep
  // Round 2: Pick B. Prune check:
  //   C: 1.5*1.5=2.25 <= 3.0? yes -> pruned
  //   D: 1.5*3.0=4.5 <= 4.0? no -> keep
  //   E: 1.5*4.0=6.0 <= 5.0? no -> keep
  // Round 3: Pick D. Done, 3 selected.
  {
    int rc = diskann_prune_select(inter, p_distances, 5, 1.5f, 3, selected, &count);
    assert(rc == 0);
    assert(count == 3);
    assert(selected[0] == 1); // A
    assert(selected[1] == 1); // B
    assert(selected[3] == 1); // D
    assert(selected[2] == 0); // C pruned
    assert(selected[4] == 0); // E not reached
  }

  // R > num_candidates with very high alpha (no pruning): select all
  {
    int rc = diskann_prune_select(inter, p_distances, 5, 100.0f, 10, selected, &count);
    assert(rc == 0);
    assert(count == 5);
  }

  // Empty candidate set
  {
    int rc = diskann_prune_select(NULL, NULL, 0, 1.2f, 3, selected, &count);
    assert(rc == 0);
    assert(count == 0);
  }

  printf("  All diskann_prune_select tests passed.\n");
}

void test_diskann_quantized_vector_byte_size() {
  printf("Starting %s...\n", __func__);

  // Binary quantizer: 1 bit per dimension, so 128 dims = 16 bytes
  assert(diskann_quantized_vector_byte_size(VEC0_DISKANN_QUANTIZER_BINARY, 128) == 16);
  assert(diskann_quantized_vector_byte_size(VEC0_DISKANN_QUANTIZER_BINARY, 8) == 1);
  assert(diskann_quantized_vector_byte_size(VEC0_DISKANN_QUANTIZER_BINARY, 1024) == 128);

  // INT8 quantizer: 1 byte per dimension
  assert(diskann_quantized_vector_byte_size(VEC0_DISKANN_QUANTIZER_INT8, 128) == 128);
  assert(diskann_quantized_vector_byte_size(VEC0_DISKANN_QUANTIZER_INT8, 1) == 1);
  assert(diskann_quantized_vector_byte_size(VEC0_DISKANN_QUANTIZER_INT8, 768) == 768);

  printf("  All diskann_quantized_vector_byte_size tests passed.\n");
}

void test_diskann_config_defaults() {
  printf("Starting %s...\n", __func__);

  // A freshly zero-initialized VectorColumnDefinition should have diskann.enabled == 0
  struct VectorColumnDefinition col;
  memset(&col, 0, sizeof(col));
  assert(col.index_type != VEC0_INDEX_TYPE_DISKANN);
  assert(col.diskann.n_neighbors == 0);
  assert(col.diskann.search_list_size == 0);

  // Verify parsing a normal vector column still works and diskann is not enabled
  {
    const char *input = "embedding float[768]";
    int rc = vec0_parse_vector_column(input, (int)strlen(input), &col);
    assert(rc == 0 /* SQLITE_OK */);
    assert(col.index_type != VEC0_INDEX_TYPE_DISKANN);
    sqlite3_free(col.name);
  }

  printf("  All diskann_config_defaults tests passed.\n");
}

// ======================================================================
// Additional DiskANN unit tests
// ======================================================================

void test_diskann_quantize_int8() {
  printf("Starting %s...\n", __func__);

  // INT8 quantization uses fixed range [-1, 1]:
  //   step = 2.0 / 255.0
  //   out[i] = (i8)((src[i] + 1.0) / step - 128.0)
  float src[4] = {-1.0f, 0.0f, 0.5f, 1.0f};
  unsigned char out[4];

  int rc = diskann_quantize_vector(src, 4, VEC0_DISKANN_QUANTIZER_INT8, out);
  assert(rc == 0);

  int8_t *signed_out = (int8_t *)out;
  // -1.0 -> (0/step) - 128 = -128
  assert(signed_out[0] == -128);
  // 0.0 -> (1.0/step) - 128 ~= 127.5 - 128 ~= -0.5 -> (i8)(-0.5) = 0
  assert(signed_out[1] >= -2 && signed_out[1] <= 2);
  // 0.5 -> (1.5/step) - 128 ~= 191.25 - 128 = 63.25 -> (i8) 63
  assert(signed_out[2] >= 60 && signed_out[2] <= 66);
  // 1.0 -> should be close to 127 (may have float precision issues)
  assert(signed_out[3] >= 126 && signed_out[3] <= 127);

  printf("  All diskann_quantize_int8 tests passed.\n");
}

void test_diskann_quantize_binary_16d() {
  printf("Starting %s...\n", __func__);

  // 16-dimensional vector (2 bytes output)
  float src[16] = {
    1.0f, -1.0f, 0.5f, -0.5f,  // byte 0: bit0=1, bit1=0, bit2=1, bit3=0
    0.1f, -0.1f, 0.0f, 100.0f, // byte 0: bit4=1, bit5=0, bit6=0, bit7=1
    -1.0f, 1.0f, 1.0f, 1.0f,   // byte 1: bit0=0, bit1=1, bit2=1, bit3=1
    -1.0f, -1.0f, 1.0f, -1.0f  // byte 1: bit4=0, bit5=0, bit6=1, bit7=0
  };
  unsigned char out[2];

  int rc = diskann_quantize_vector(src, 16, VEC0_DISKANN_QUANTIZER_BINARY, out);
  assert(rc == 0);

  // byte 0: bits 0,2,4,7 set -> 0b10010101 = 0x95
  assert(out[0] == 0x95);
  // byte 1: bits 1,2,3,6 set -> 0b01001110 = 0x4E
  assert(out[1] == 0x4E);

  printf("  All diskann_quantize_binary_16d tests passed.\n");
}

void test_diskann_quantize_binary_all_positive() {
  printf("Starting %s...\n", __func__);

  float src[8] = {1.0f, 2.0f, 0.1f, 0.001f, 100.0f, 42.0f, 0.5f, 3.14f};
  unsigned char out[1];

  int rc = diskann_quantize_vector(src, 8, VEC0_DISKANN_QUANTIZER_BINARY, out);
  assert(rc == 0);
  assert(out[0] == 0xFF);  // All bits set

  printf("  All diskann_quantize_binary_all_positive tests passed.\n");
}

void test_diskann_quantize_binary_all_negative() {
  printf("Starting %s...\n", __func__);

  float src[8] = {-1.0f, -2.0f, -0.1f, -0.001f, -100.0f, -42.0f, -0.5f, 0.0f};
  unsigned char out[1];

  int rc = diskann_quantize_vector(src, 8, VEC0_DISKANN_QUANTIZER_BINARY, out);
  assert(rc == 0);
  assert(out[0] == 0x00);  // No bits set (all <= 0)

  printf("  All diskann_quantize_binary_all_negative tests passed.\n");
}

void test_diskann_candidate_list_operations() {
  printf("Starting %s...\n", __func__);

  struct DiskannCandidateList list;
  int rc = _test_diskann_candidate_list_init(&list, 5);
  assert(rc == 0);

  // Insert candidates in non-sorted order
  _test_diskann_candidate_list_insert(&list, 10, 3.0f);
  _test_diskann_candidate_list_insert(&list, 20, 1.0f);
  _test_diskann_candidate_list_insert(&list, 30, 2.0f);

  assert(_test_diskann_candidate_list_count(&list) == 3);
  // Should be sorted by distance
  assert(_test_diskann_candidate_list_rowid(&list, 0) == 20);  // dist 1.0
  assert(_test_diskann_candidate_list_rowid(&list, 1) == 30);  // dist 2.0
  assert(_test_diskann_candidate_list_rowid(&list, 2) == 10);  // dist 3.0

  assert(_test_diskann_candidate_list_distance(&list, 0) == 1.0f);
  assert(_test_diskann_candidate_list_distance(&list, 1) == 2.0f);
  assert(_test_diskann_candidate_list_distance(&list, 2) == 3.0f);

  // Deduplication: inserting same rowid with better distance should update
  _test_diskann_candidate_list_insert(&list, 10, 0.5f);
  assert(_test_diskann_candidate_list_count(&list) == 3);  // Same count
  assert(_test_diskann_candidate_list_rowid(&list, 0) == 10);  // Now first
  assert(_test_diskann_candidate_list_distance(&list, 0) == 0.5f);

  // Next unvisited: should be index 0
  int idx = _test_diskann_candidate_list_next_unvisited(&list);
  assert(idx == 0);

  // Mark visited
  _test_diskann_candidate_list_set_visited(&list, 0);
  idx = _test_diskann_candidate_list_next_unvisited(&list);
  assert(idx == 1);  // Skip visited

  // Fill to capacity (5) and try inserting a worse candidate
  _test_diskann_candidate_list_insert(&list, 40, 4.0f);
  _test_diskann_candidate_list_insert(&list, 50, 5.0f);
  assert(_test_diskann_candidate_list_count(&list) == 5);

  // Insert worse than worst -> should be discarded
  int inserted = _test_diskann_candidate_list_insert(&list, 60, 10.0f);
  assert(inserted == 0);
  assert(_test_diskann_candidate_list_count(&list) == 5);

  // Insert better than worst -> should replace worst
  inserted = _test_diskann_candidate_list_insert(&list, 60, 3.5f);
  assert(inserted == 1);
  assert(_test_diskann_candidate_list_count(&list) == 5);

  _test_diskann_candidate_list_free(&list);

  printf("  All diskann_candidate_list_operations tests passed.\n");
}

void test_diskann_visited_set_operations() {
  printf("Starting %s...\n", __func__);

  struct DiskannVisitedSet set;
  int rc = _test_diskann_visited_set_init(&set, 32);
  assert(rc == 0);

  // Empty set
  assert(_test_diskann_visited_set_contains(&set, 1) == 0);
  assert(_test_diskann_visited_set_contains(&set, 100) == 0);

  // Insert and check
  int inserted = _test_diskann_visited_set_insert(&set, 42);
  assert(inserted == 1);
  assert(_test_diskann_visited_set_contains(&set, 42) == 1);
  assert(_test_diskann_visited_set_contains(&set, 43) == 0);

  // Double insert returns 0
  inserted = _test_diskann_visited_set_insert(&set, 42);
  assert(inserted == 0);

  // Insert several
  _test_diskann_visited_set_insert(&set, 1);
  _test_diskann_visited_set_insert(&set, 2);
  _test_diskann_visited_set_insert(&set, 100);
  _test_diskann_visited_set_insert(&set, 999);
  assert(_test_diskann_visited_set_contains(&set, 1) == 1);
  assert(_test_diskann_visited_set_contains(&set, 2) == 1);
  assert(_test_diskann_visited_set_contains(&set, 100) == 1);
  assert(_test_diskann_visited_set_contains(&set, 999) == 1);
  assert(_test_diskann_visited_set_contains(&set, 3) == 0);

  // SQLite rowid zero must be tracked like every other rowid.
  assert(_test_diskann_visited_set_contains(&set, 0) == 0);
  inserted = _test_diskann_visited_set_insert(&set, 0);
  assert(inserted == 1);
  assert(_test_diskann_visited_set_contains(&set, 0) == 1);
  assert(_test_diskann_visited_set_insert(&set, 0) == 0);

  // Searches can visit more unique nodes than their beam size.
  for (i64 i = -1000; i < 1000; i++) {
    _test_diskann_visited_set_insert(&set, i);
  }
  for (i64 i = -1000; i < 1000; i++) {
    assert(_test_diskann_visited_set_contains(&set, i) == 1);
    assert(_test_diskann_visited_set_insert(&set, i) == 0);
  }
  assert(_test_diskann_visited_set_insert(&set, INT64_MIN) == 1);
  assert(_test_diskann_visited_set_insert(&set, INT64_MAX) == 1);
  assert(_test_diskann_visited_set_contains(&set, INT64_MIN) == 1);
  assert(_test_diskann_visited_set_contains(&set, INT64_MAX) == 1);

  _test_diskann_visited_set_free(&set);

  printf("  All diskann_visited_set_operations tests passed.\n");
}

void test_diskann_visited_set_allocation_failure() {
  printf("Starting %s...\n", __func__);
  struct DiskannVisitedSet set;
  assert(diskann_visited_set_init(&set, 16) == SQLITE_OK);
  // Fill to the growth boundary, then deny the next allocation.
  for (int i = 1; i <= 8; i++) assert(diskann_visited_set_insert(&set, i) == 1);
  sqlite3_int64 oldLimit = sqlite3_hard_heap_limit64(sqlite3_memory_used());
  int duplicate = diskann_visited_set_insert(&set, 1);
  int inserted = diskann_visited_set_insert(&set, 9);
  sqlite3_hard_heap_limit64(oldLimit);
  assert(inserted < 0);
  assert(duplicate == 0);
  for (int i = 1; i <= 8; i++) assert(diskann_visited_set_contains(&set, i));
  assert(!diskann_visited_set_contains(&set, 9));
  assert(diskann_visited_set_insert(&set, 9) == 1);
  diskann_visited_set_free(&set);
  assert(diskann_visited_set_init(&set, INT_MAX) == SQLITE_NOMEM);
}

void test_diskann_prune_select_single_candidate() {
  printf("Starting %s...\n", __func__);

  float p_distances[1] = {5.0f};
  float inter[1] = {0.0f};
  int selected[1];
  int count;

  int rc = diskann_prune_select(inter, p_distances, 1, 1.0f, 3, selected, &count);
  assert(rc == 0);
  assert(count == 1);
  assert(selected[0] == 1);

  printf("  All diskann_prune_select_single_candidate tests passed.\n");
}

void test_diskann_prune_select_all_identical_distances() {
  printf("Starting %s...\n", __func__);

  float p_distances[4] = {2.0f, 2.0f, 2.0f, 2.0f};
  // All inter-distances are equal too
  float inter[16] = {
    0.0f, 1.0f, 1.0f, 1.0f,
    1.0f, 0.0f, 1.0f, 1.0f,
    1.0f, 1.0f, 0.0f, 1.0f,
    1.0f, 1.0f, 1.0f, 0.0f,
  };
  int selected[4];
  int count;

  // alpha=1.0: pick first, then check if alpha * inter[0][j] <= p_dist[j]
  // 1.0 * 1.0 <= 2.0? yes, so all are pruned after picking the first
  int rc = diskann_prune_select(inter, p_distances, 4, 1.0f, 4, selected, &count);
  assert(rc == 0);
  assert(count >= 1);  // At least one selected

  printf("  All diskann_prune_select_all_identical_distances tests passed.\n");
}

void test_diskann_prune_select_max_neighbors_1() {
  printf("Starting %s...\n", __func__);

  float p_distances[3] = {1.0f, 2.0f, 3.0f};
  float inter[9] = {
    0.0f, 5.0f, 5.0f,
    5.0f, 0.0f, 5.0f,
    5.0f, 5.0f, 0.0f,
  };
  int selected[3];
  int count;

  // R=1: should select exactly 1
  int rc = diskann_prune_select(inter, p_distances, 3, 1.0f, 1, selected, &count);
  assert(rc == 0);
  assert(count == 1);
  assert(selected[0] == 1);  // First (closest) is selected

  printf("  All diskann_prune_select_max_neighbors_1 tests passed.\n");
}

#endif /* SQLITE_VEC_ENABLE_DISKANN */

// Runs a full scan of a 16-row, two-chunk vec0 table and, after `stopAt` rows,
// rolls back a transaction that changed the schema on the same connection. That
// rollback invalidates the scan's blob handle, which then answers
// SQLITE_ABORT_ROLLBACK when the connection has extended result codes on; the
// scan must replace the handle and return every row, as with them off.
static void fullscan_across_schema_rollback(int extendedCodes, int stopAt) {
  sqlite3 *db;
  sqlite3_stmt *stmt;
  int rc = sqlite3_open(":memory:", &db);
  assert(rc == SQLITE_OK);
  rc = sqlite3_vec_init(db, NULL, NULL);
  assert(rc == SQLITE_OK);
  sqlite3_extended_result_codes(db, extendedCodes);
  rc = sqlite3_exec(
      db, "create virtual table v using vec0(a float[2], chunk_size=8)", 0, 0,
      0);
  assert(rc == SQLITE_OK);
  for (int i = 1; i <= 16; i++) {
    char sql[64];
    snprintf(sql, sizeof sql, "insert into v(rowid, a) values (%d, '[%d, 0]')",
             i, i);
    rc = sqlite3_exec(db, sql, 0, 0, 0);
    assert(rc == SQLITE_OK);
  }
  rc = sqlite3_prepare_v2(db, "select rowid, a from v", -1, &stmt, 0);
  assert(rc == SQLITE_OK);
  int rows = 0;
  while ((rc = sqlite3_step(stmt)) == SQLITE_ROW) {
    rows++;
    assert(sqlite3_column_int64(stmt, 0) == rows);
    assert(((const float *)sqlite3_column_blob(stmt, 1))[0] == rows);
    if (rows == stopAt) {
      int rrc =
          sqlite3_exec(db, "begin; create table u(y); rollback;", 0, 0, 0);
      assert(rrc == SQLITE_OK);
    }
  }
  assert(rc == SQLITE_DONE);
  assert(rows == 16);
  sqlite3_finalize(stmt);
  sqlite3_close(db);
}

void test_vec0_fullscan_schema_rollback() {
  printf("Starting %s...\n", __func__);
  for (int extendedCodes = 0; extendedCodes <= 1; extendedCodes++) {
    // Mid-chunk the read fails; at a chunk's last row the next reopen does.
    fullscan_across_schema_rollback(extendedCodes, 3);
    fullscan_across_schema_rollback(extendedCodes, 8);
  }
}

static void test_graph_cache_module_lifetime(void) {
  sqlite3 *db = NULL;
  sqlite3_stmt *stmt = NULL;
  assert(sqlite3_open(":memory:", &db) == SQLITE_OK);
  assert(sqlite3_vec_init(db, NULL, NULL) == SQLITE_OK);
  assert(sqlite3_exec(db, "CREATE TABLE e(src,dst); INSERT INTO e VALUES(1,2);"
                         "SELECT * FROM graph_bfs('e','src','dst',1);", NULL, NULL, NULL) == SQLITE_OK);
  assert(sqlite3_drop_modules(db, NULL) == SQLITE_OK);
  assert(sqlite3_prepare_v2(db, "SELECT graph_cache_bytes()", -1, &stmt, NULL) == SQLITE_OK);
  assert(sqlite3_step(stmt) == SQLITE_ROW);
  assert(sqlite3_column_int64(stmt, 0) > 0);
  sqlite3_finalize(stmt);
  assert(sqlite3_close(db) == SQLITE_OK);
}

static void test_graph_witness_arena_boundaries(void) {
  sqlite3 *db = NULL;
  sqlite3_stmt *stmt = NULL;
  assert(sqlite3_open(":memory:", &db) == SQLITE_OK);
  assert(sqlite3_vec_init(db, NULL, NULL) == SQLITE_OK);
  assert(sqlite3_exec(db, "CREATE TABLE e(id,src,dst);"
                         "INSERT INTO e VALUES(0,0,1),(1,1,2),(2,2,3);",
                      NULL, NULL, NULL) == SQLITE_OK);
  assert(sqlite3_prepare_v2(db,
      "SELECT graph_witness('e','src','dst','id',0,3,1000,?)", -1, &stmt, NULL) == SQLITE_OK);
  int failures = 0, successes = 0;
  for (int bytes = 128; bytes < 1024; bytes++) {
    sqlite3_reset(stmt);
    sqlite3_bind_int(stmt, 1, bytes);
    int rc = sqlite3_step(stmt);
    if (rc == SQLITE_ROW) {
      assert(strcmp((const char *)sqlite3_column_text(stmt, 0),
                    "[[0,null],[1,0],[2,1],[3,2]]") == 0);
      successes++;
    } else {
      assert(rc == SQLITE_TOOBIG);
      failures++;
    }
  }
  assert(failures && successes);
  sqlite3_finalize(stmt);
  assert(sqlite3_close(db) == SQLITE_OK);
}

static void test_flat_selective_blob_reads(void) {
  sqlite3 *db = NULL;
  sqlite3_blob *blob = NULL;
  const int count = 1024, stride = 512, bytes = count * stride;
  u8 selected[128] = {0};
  u8 *data = sqlite3_malloc(bytes);
  assert(data);
  assert(sqlite3_open(":memory:", &db) == SQLITE_OK);
  assert(sqlite3_exec(db, "CREATE TABLE blobs(data);"
                         "INSERT INTO blobs VALUES(zeroblob(524288));",
                      NULL, NULL, NULL) == SQLITE_OK);
  assert(sqlite3_blob_open(db, "main", "blobs", "data", 1, 0, &blob) == SQLITE_OK);
  bitmap_set(selected, 0, 1);
  bitmap_set(selected, 3, 1);
  bitmap_set(selected, 4, 1);
  bitmap_set(selected, 1023, 1);
  memset(data, 0xa5, bytes);
  assert(vec0_read_vector_chunk(blob, data, selected, count, stride, 0) == SQLITE_OK);
  for (int i = 0; i < bytes; i++)
    assert(data[i] == (bitmap_get(selected, i / stride) ? 0 : 0xa5));
  bitmap_fill(selected, count);
  assert(vec0_read_vector_chunk(blob, data, selected, count, stride, 0) == SQLITE_OK);
  for (int i = 0; i < bytes; i++) assert(data[i] == 0);
  // An expired SQLite BLOB must fail the read, then allow a fresh-handle retry.
  assert(sqlite3_exec(db, "UPDATE blobs SET data=zeroblob(524288)",
                      NULL, NULL, NULL) == SQLITE_OK);
  assert(vec0_read_vector_chunk(blob, data, selected, count, stride, 0) == SQLITE_ABORT);
  bitmap_clear(selected, count);
  bitmap_set(selected, 3, 1);
  assert(vec0_read_vector_chunk(blob, data, selected, count, stride, 0) == SQLITE_ABORT);
  sqlite3_blob_close(blob);
  assert(sqlite3_blob_open(db, "main", "blobs", "data", 1, 0, &blob) == SQLITE_OK);
  bitmap_clear(selected, count);
  bitmap_set(selected, 1023, 1);
  assert(vec0_read_vector_chunk(blob, data, selected, count, stride, 0) == SQLITE_OK);
  // The BLOB offset applies to the source, never to the window buffer.
  sqlite3_blob_close(blob);
  assert(sqlite3_blob_open(db, "main", "blobs", "data", 1, 1, &blob) == SQLITE_OK);
  const u8 marker = 0x42;
  assert(sqlite3_blob_write(blob, &marker, 1, bytes - stride) == SQLITE_OK);
  const int half = count / 2;
  memset(data, 0xa5, bytes);
  u8 *last = selected + half / CHAR_BIT;
  assert(vec0_read_vector_chunk(blob, data, last, half, stride, bytes / 2) == SQLITE_OK);
  assert(data[bytes / 2 - stride] == marker && data[bytes - stride] == 0xa5);
  bitmap_fill(last, half);
  memset(data, 0xa5, bytes);
  assert(vec0_read_vector_chunk(blob, data, last, half, stride, bytes / 2) == SQLITE_OK);
  assert(data[bytes / 2 - stride] == marker && data[bytes - stride] == 0xa5);
  sqlite3_blob_close(blob);
  sqlite3_free(data);
  assert(sqlite3_close(db) == SQLITE_OK);
}

static int deny_auxiliary_drop(void *context, int action, const char *name,
                               const char *column, const char *schema,
                               const char *source) {
  (void)column;
  (void)schema;
  (void)source;
  if (action == SQLITE_DROP_TABLE && strcmp(name, "t_auxiliary") == 0) {
    (*(int *)context)++;
    return SQLITE_DENY;
  }
  return SQLITE_OK;
}

static void test_vec0_failed_drop_preserves_vtab(void) {
  const char *indexes[] = {"", "indexed by hnsw()"};
  for (unsigned i = 0; i < sizeof(indexes) / sizeof(indexes[0]); i++) {
    sqlite3 *db = NULL;
    sqlite3_stmt *stmt = NULL;
    int denied = 0;
    assert(sqlite3_open(":memory:", &db) == SQLITE_OK);
    assert(sqlite3_vec_init(db, NULL, NULL) == SQLITE_OK);
    char *sql = sqlite3_mprintf("CREATE VIRTUAL TABLE t USING vec0(v float[2] %s,+doc blob);"
                               "INSERT INTO t(rowid,v,doc) VALUES(1,'[1,0]',x'00ff');", indexes[i]);
    assert(sql);
    assert(sqlite3_exec(db, sql, NULL, NULL, NULL) == SQLITE_OK);
    sqlite3_free(sql);
    assert(sqlite3_set_authorizer(db, deny_auxiliary_drop, &denied) == SQLITE_OK);
    assert(sqlite3_exec(db, "DROP TABLE t", NULL, NULL, NULL) != SQLITE_OK);
    assert(denied == 1);
    assert(sqlite3_set_authorizer(db, NULL, NULL) == SQLITE_OK);
    assert(sqlite3_prepare_v2(db, "SELECT rowid,hex(doc) FROM t", -1, &stmt, NULL) == SQLITE_OK);
    assert(sqlite3_step(stmt) == SQLITE_ROW);
    assert(sqlite3_column_int64(stmt, 0) == 1);
    assert(strcmp((const char *)sqlite3_column_text(stmt, 1), "00FF") == 0);
    assert(sqlite3_step(stmt) == SQLITE_DONE);
    sqlite3_finalize(stmt);
    assert(sqlite3_exec(db, "INSERT INTO t(rowid,v) VALUES(2,'[2,0]');DROP TABLE t;",
                        NULL, NULL, NULL) == SQLITE_OK);
    assert(sqlite3_close(db) == SQLITE_OK);
  }
}

typedef struct MockV3Store {
  int search_calls;
  int scan_calls;
  int force_fallback;
  float vecs[2][2];
} MockV3Store;

static MockV3Store g_mock_v3;

static int mock_v3_open(sqlite3 *db, const char *zSchema, const char *zTable,
                        const char *zUri, int bCreate, int nAux,
                        const char *const *azAux, const int *aAuxType, int nVec,
                        const char *const *azVec, const int *aVecBytes,
                        const int *aVecDims, sqlite3_vec_storage **ppStore,
                        char **pzErr) {
  (void)db; (void)zSchema; (void)zTable; (void)zUri; (void)bCreate;
  (void)nAux; (void)azAux; (void)aAuxType; (void)nVec; (void)azVec;
  (void)aVecBytes; (void)aVecDims; (void)pzErr;
  memset(&g_mock_v3, 0, sizeof(g_mock_v3));
  g_mock_v3.vecs[0][0] = 1.0f; g_mock_v3.vecs[0][1] = 0.0f;
  g_mock_v3.vecs[1][0] = 0.0f; g_mock_v3.vecs[1][1] = 1.0f;
  *ppStore = (sqlite3_vec_storage *)&g_mock_v3;
  return SQLITE_OK;
}
static void mock_v3_close(sqlite3_vec_storage *p) { (void)p; }
static int mock_v3_destroy(sqlite3_vec_storage *p) { (void)p; return SQLITE_OK; }
static int mock_v3_rename(sqlite3_vec_storage *p, const char *z) { (void)p; (void)z; return SQLITE_OK; }
static int mock_v3_put(sqlite3_vec_storage *p, sqlite3_int64 rowid,
                       sqlite3_value **apAux, const void *const *apVec) {
  (void)p; (void)rowid; (void)apAux; (void)apVec; return SQLITE_OK;
}
static int mock_v3_set(sqlite3_vec_storage *p, sqlite3_int64 r, int c, sqlite3_value *v) {
  (void)p; (void)r; (void)c; (void)v; return SQLITE_OK;
}
static int mock_v3_set_vec(sqlite3_vec_storage *p, sqlite3_int64 r, int i, const void *v) {
  (void)p; (void)r; (void)i; (void)v; return SQLITE_OK;
}
static int mock_v3_delete(sqlite3_vec_storage *p, sqlite3_int64 r) { (void)p; (void)r; return SQLITE_OK; }
static int mock_v3_column(sqlite3_vec_storage *p, sqlite3_int64 r, int c, sqlite3_context *ctx) {
  (void)p; (void)r; (void)c; sqlite3_result_null(ctx); return SQLITE_OK;
}
static int mock_v3_read(sqlite3_vec_storage *p, sqlite3_int64 r, int c, const void **pp, int *pn) {
  (void)p; (void)r; (void)c; *pp = NULL; *pn = 0; return SQLITE_OK;
}
static int mock_v3_scan(sqlite3_vec_storage *p, int c,
                        int (*cb)(void *, sqlite3_int64, const void *, int), void *arg) {
  MockV3Store *m = (MockV3Store *)p;
  (void)c;
  m->scan_calls++;
  int rc = cb(arg, 1, m->vecs[0], (int)sizeof(m->vecs[0]));
  if (rc != SQLITE_OK) return rc;
  return cb(arg, 2, m->vecs[1], (int)sizeof(m->vecs[1]));
}
static int mock_v3_prefetch(sqlite3_vec_storage *p, const sqlite3_int64 *a, int n) {
  (void)p; (void)a; (void)n; return SQLITE_OK;
}
static int mock_v3_tx0(sqlite3_vec_storage *p) { (void)p; return SQLITE_OK; }
static int mock_v3_tx1(sqlite3_vec_storage *p, int i) { (void)p; (void)i; return SQLITE_OK; }
static const char *mock_v3_errmsg(sqlite3_vec_storage *p) { (void)p; return ""; }
static int mock_v3_command(sqlite3_vec_storage *p, const char *z) {
  MockV3Store *m = (MockV3Store *)p;
  if (strcmp(z, "fallback=1") == 0) { m->force_fallback = 1; return SQLITE_OK; }
  if (strcmp(z, "fallback=0") == 0) { m->force_fallback = 0; return SQLITE_OK; }
  return SQLITE_EMPTY;
}
static int mock_v3_search(sqlite3_vec_storage *p, int iVec, const void *pQuery, int nQueryBytes,
                          int metric, sqlite3_int64 k, const sqlite3_int64 *aAllow, int nAllow,
                          sqlite3_int64 *aOutRowids, float *aOutDistances, int *pnOut) {
  MockV3Store *m = (MockV3Store *)p;
  (void)iVec; (void)pQuery; (void)nQueryBytes; (void)metric;
  m->search_calls++;
  if (m->force_fallback) return SQLITE_EMPTY;
  int out = 0;
  sqlite3_int64 cand_ids[2] = {2, 1};
  float cand_d[2] = {0.1f, 0.9f};
  for (int i = 0; i < 2 && out < k; i++) {
    if (aAllow && nAllow >= 0) {
      int ok = 0;
      for (int j = 0; j < nAllow; j++) {
        if (aAllow[j] == cand_ids[i]) { ok = 1; break; }
      }
      if (!ok) continue;
    }
    aOutRowids[out] = cand_ids[i];
    aOutDistances[out] = cand_d[i];
    out++;
  }
  *pnOut = out;
  return SQLITE_OK;
}
static int mock_v3_stats(sqlite3_vec_storage *p, int iCol, sqlite3_vec_storage_stats *pOut) {
  (void)p;
  pOut->nRows = 2;
  pOut->nFragments = 1;
  pOut->hasMinMax = (iCol >= 0) ? 1 : 0;
  pOut->minVal = 10.0;
  pOut->maxVal = 90.0;
  return SQLITE_OK;
}

static const sqlite3_vec_storage_methods g_mock_v3_methods = {
  SQLITE_VEC_STORAGE_VERSION,
  mock_v3_open, mock_v3_close, mock_v3_destroy, mock_v3_rename,
  mock_v3_put, mock_v3_set, mock_v3_set_vec, mock_v3_delete,
  mock_v3_column, mock_v3_read, mock_v3_scan, mock_v3_prefetch,
  mock_v3_tx0, mock_v3_tx0, mock_v3_tx0, mock_v3_tx1, mock_v3_tx1, mock_v3_tx1,
  mock_v3_errmsg, mock_v3_command, mock_v3_search, mock_v3_stats
};

static void test_storage_abi_v3_search_and_stats(void) {
  printf("Starting %s...\n", __func__);
  sqlite3 *db = NULL;
  sqlite3_stmt *stmt = NULL;
  assert(sqlite3_open(":memory:", &db) == SQLITE_OK);
  assert(sqlite3_vec_init(db, NULL, NULL) == SQLITE_OK);
  assert(sqlite3_set_clientdata(db, SQLITE_VEC_STORAGE_KEY_PREFIX "mockv3",
                                (void *)&g_mock_v3_methods, NULL) == SQLITE_OK);
  assert(sqlite3_exec(db, "CREATE VIRTUAL TABLE tv3 USING vec0(v float[2], storage=mockv3);",
                      NULL, NULL, NULL) == SQLITE_OK);

  // 1. Pushdown xSearch handles unfiltered KNN without calling xScan.
  assert(sqlite3_prepare_v2(db, "SELECT rowid, distance FROM tv3 WHERE v MATCH '[0,1]' AND k = 1",
                            -1, &stmt, NULL) == SQLITE_OK);
  assert(sqlite3_step(stmt) == SQLITE_ROW);
  assert(sqlite3_column_int64(stmt, 0) == 2);
  assert(sqlite3_step(stmt) == SQLITE_DONE);
  sqlite3_finalize(stmt);
  assert(g_mock_v3.search_calls == 1);
  assert(g_mock_v3.scan_calls == 0);

  // 2. Pushdown xSearch receives rowid IN allowlist.
  assert(sqlite3_prepare_v2(db, "SELECT rowid FROM tv3 WHERE v MATCH '[0,1]' AND k = 2 AND rowid IN (1)",
                            -1, &stmt, NULL) == SQLITE_OK);
  assert(sqlite3_step(stmt) == SQLITE_ROW);
  assert(sqlite3_column_int64(stmt, 0) == 1);
  assert(sqlite3_step(stmt) == SQLITE_DONE);
  sqlite3_finalize(stmt);
  assert(g_mock_v3.search_calls == 2);
  assert(g_mock_v3.scan_calls == 0);

  // 3. Returning SQLITE_EMPTY from xSearch transparently falls back to xScan.
  assert(sqlite3_exec(db, "INSERT INTO tv3(tv3) VALUES('fallback=1');", NULL, NULL, NULL) == SQLITE_OK);
  assert(sqlite3_prepare_v2(db, "SELECT rowid FROM tv3 WHERE v MATCH '[1,0]' AND k = 1",
                            -1, &stmt, NULL) == SQLITE_OK);
  assert(sqlite3_step(stmt) == SQLITE_ROW);
  assert(sqlite3_column_int64(stmt, 0) == 1);
  sqlite3_finalize(stmt);
  assert(g_mock_v3.search_calls == 3);
  assert(g_mock_v3.scan_calls == 1);

  // 4. Verify xStats contract directly.
  sqlite3_vec_storage_stats st;
  memset(&st, 0, sizeof(st));
  assert(g_mock_v3_methods.xStats((sqlite3_vec_storage *)&g_mock_v3, 0, &st) == SQLITE_OK);
  assert(st.nRows == 2 && st.nFragments == 1 && st.hasMinMax == 1 && st.minVal == 10.0 && st.maxVal == 90.0);

  assert(sqlite3_close(db) == SQLITE_OK);
  printf("  All storage ABI v3 tests passed.\n");
}

typedef struct MockV3ExactStore {
  int n_rows;
  float vecs[5][2];
  const char *payloads[5];
  int search_calls;
  int scan_calls;
  int prefetch_calls;
  int prefetched_rows;
  int column_calls;
  int read_calls;
  int fail_prefetch_rc;
  int fail_column_rc;
  int fail_read_rc;
  const char *last_err;
} MockV3ExactStore;

static MockV3ExactStore g_mock_v3_exact;

static void mock_v3_exact_reset_counters(void) {
  g_mock_v3_exact.search_calls = 0;
  g_mock_v3_exact.scan_calls = 0;
  g_mock_v3_exact.prefetch_calls = 0;
  g_mock_v3_exact.prefetched_rows = 0;
  g_mock_v3_exact.column_calls = 0;
  g_mock_v3_exact.read_calls = 0;
  g_mock_v3_exact.fail_prefetch_rc = SQLITE_OK;
  g_mock_v3_exact.fail_column_rc = SQLITE_OK;
  g_mock_v3_exact.fail_read_rc = SQLITE_OK;
  g_mock_v3_exact.last_err = "";
}

static int mock_v3_exact_open(sqlite3 *db, const char *zSchema, const char *zTable,
                              const char *zUri, int bCreate, int nAux,
                              const char *const *azAux, const int *aAuxType, int nVec,
                              const char *const *azVec, const int *aVecBytes,
                              const int *aVecDims, sqlite3_vec_storage **ppStore,
                              char **pzErr) {
  (void)db; (void)zSchema; (void)zTable; (void)zUri; (void)bCreate;
  (void)nAux; (void)azAux; (void)aAuxType; (void)nVec; (void)azVec;
  (void)aVecBytes; (void)aVecDims; (void)pzErr;
  mock_v3_exact_reset_counters();
  *ppStore = (sqlite3_vec_storage *)&g_mock_v3_exact;
  return SQLITE_OK;
}

static int mock_v3_exact_column(sqlite3_vec_storage *p, sqlite3_int64 r, int c,
                                sqlite3_context *ctx) {
  MockV3ExactStore *m = (MockV3ExactStore *)p;
  (void)c;
  m->column_calls++;
  if (m->fail_column_rc != SQLITE_OK) {
    m->last_err = "mock column read error";
    return m->fail_column_rc;
  }
  if (r < 1 || r > m->n_rows) {
    sqlite3_result_null(ctx);
    return SQLITE_OK;
  }
  sqlite3_result_text(ctx, m->payloads[r - 1], -1, SQLITE_STATIC);
  return SQLITE_OK;
}

static int mock_v3_exact_read(sqlite3_vec_storage *p, sqlite3_int64 r, int c,
                              const void **pp, int *pn) {
  MockV3ExactStore *m = (MockV3ExactStore *)p;
  (void)c;
  m->read_calls++;
  if (m->fail_read_rc != SQLITE_OK) {
    m->last_err = "mock vector read error";
    return m->fail_read_rc;
  }
  if (r < 1 || r > m->n_rows) {
    *pp = NULL;
    *pn = 0;
    return SQLITE_OK;
  }
  *pp = m->vecs[r - 1];
  *pn = (int)sizeof(m->vecs[0]);
  return SQLITE_OK;
}

static int mock_v3_exact_scan(sqlite3_vec_storage *p, int c,
                              int (*cb)(void *, sqlite3_int64, const void *, int),
                              void *arg) {
  MockV3ExactStore *m = (MockV3ExactStore *)p;
  (void)c;
  m->scan_calls++;
  for (int i = 0; i < m->n_rows; i++) {
    int rc = cb(arg, i + 1, m->vecs[i], (int)sizeof(m->vecs[i]));
    if (rc != SQLITE_OK) return rc;
  }
  return SQLITE_OK;
}

static int mock_v3_exact_prefetch(sqlite3_vec_storage *p, const sqlite3_int64 *a, int n) {
  MockV3ExactStore *m = (MockV3ExactStore *)p;
  (void)a;
  m->prefetch_calls++;
  m->prefetched_rows += n;
  if (m->fail_prefetch_rc != SQLITE_OK) {
    m->last_err = "mock prefetch io error";
    return m->fail_prefetch_rc;
  }
  return SQLITE_OK;
}

static const char *mock_v3_exact_errmsg(sqlite3_vec_storage *p) {
  MockV3ExactStore *m = (MockV3ExactStore *)p;
  return m->last_err ? m->last_err : "";
}

static float mock_l2_2d(const float *a, const float *b) {
  float dx = a[0] - b[0];
  float dy = a[1] - b[1];
  return sqrtf(dx * dx + dy * dy);
}

static int mock_v3_exact_search(sqlite3_vec_storage *p, int iVec, const void *pQuery,
                                int nQueryBytes, int metric, sqlite3_int64 k,
                                const sqlite3_int64 *aAllow, int nAllow,
                                sqlite3_int64 *aOutRowids, float *aOutDistances,
                                int *pnOut) {
  MockV3ExactStore *m = (MockV3ExactStore *)p;
  (void)iVec; (void)nQueryBytes; (void)metric;
  m->search_calls++;
  const float *q = (const float *)pQuery;
  sqlite3_int64 ids[5];
  float dists[5];
  int n = 0;
  for (int i = 0; i < m->n_rows; i++) {
    sqlite3_int64 rowid = i + 1;
    if (aAllow && nAllow >= 0) {
      int ok = 0;
      for (int j = 0; j < nAllow; j++) {
        if (aAllow[j] == rowid) { ok = 1; break; }
      }
      if (!ok) continue;
    }
    float d = mock_l2_2d(q, m->vecs[i]);
    int pos = n++;
    while (pos > 0 && dists[pos - 1] > d) {
      ids[pos] = ids[pos - 1];
      dists[pos] = dists[pos - 1];
      pos--;
    }
    ids[pos] = rowid;
    dists[pos] = d;
  }
  int out = n < (int)k ? n : (int)k;
  for (int i = 0; i < out; i++) {
    aOutRowids[i] = ids[i];
    aOutDistances[i] = dists[i];
  }
  *pnOut = out;
  return SQLITE_OK;
}

static const sqlite3_vec_storage_methods g_mock_v3_exact_methods = {
  SQLITE_VEC_STORAGE_VERSION,
  mock_v3_exact_open, mock_v3_close, mock_v3_destroy, mock_v3_rename,
  mock_v3_put, mock_v3_set, mock_v3_set_vec, mock_v3_delete,
  mock_v3_exact_column, mock_v3_exact_read, mock_v3_exact_scan, mock_v3_exact_prefetch,
  mock_v3_tx0, mock_v3_tx0, mock_v3_tx0, mock_v3_tx1, mock_v3_tx1, mock_v3_tx1,
  mock_v3_exact_errmsg, mock_v3_command, mock_v3_exact_search, mock_v3_stats
};

typedef struct ExactBounds {
  int has_gt; float gt_val;
  int has_ge; float ge_val;
  int has_lt; float lt_val;
  int has_le; float le_val;
} ExactBounds;

static int exact_ref_rowid_allowed(sqlite3_int64 rowid,
                                   const sqlite3_int64 *allow, int n_allow) {
  if (!allow || n_allow < 0) return 1;
  for (int j = 0; j < n_allow; j++) {
    if (allow[j] == rowid) return 1;
  }
  return 0;
}

static int exact_ref_dist_matches(float d, const ExactBounds *b) {
  if (b->has_gt && !(d > b->gt_val)) return 0;
  if (b->has_ge && !(d >= b->ge_val)) return 0;
  if (b->has_lt && !(d < b->lt_val)) return 0;
  if (b->has_le && !(d <= b->le_val)) return 0;
  return 1;
}

static int exact_ref_query(const float *q, int k, const ExactBounds *b,
                           const sqlite3_int64 *allow, int n_allow,
                           sqlite3_int64 *out_ids, float *out_dists) {
  sqlite3_int64 ids[5];
  float dists[5];
  int n = 0;
  for (int i = 0; i < g_mock_v3_exact.n_rows; i++) {
    sqlite3_int64 rowid = i + 1;
    if (!exact_ref_rowid_allowed(rowid, allow, n_allow)) continue;
    float d = mock_l2_2d(q, g_mock_v3_exact.vecs[i]);
    if (!exact_ref_dist_matches(d, b)) continue;
    int pos = n++;
    while (pos > 0 && dists[pos - 1] > d) {
      ids[pos] = ids[pos - 1];
      dists[pos] = dists[pos - 1];
      pos--;
    }
    ids[pos] = rowid;
    dists[pos] = d;
  }
  int out = n < k ? n : k;
  for (int i = 0; i < out; i++) {
    out_ids[i] = ids[i];
    out_dists[i] = dists[i];
  }
  return out;
}

static void assert_query_matches_exact(sqlite3 *db, const char *sql,
                                       const float *q, int k,
                                       int has_gt, float gt_val,
                                       int has_ge, float ge_val,
                                       int has_lt, float lt_val,
                                       int has_le, float le_val,
                                       const sqlite3_int64 *allow, int n_allow,
                                       int expect_search, int expect_scan) {
  ExactBounds b = {has_gt, gt_val, has_ge, ge_val, has_lt, lt_val, has_le, le_val};
  sqlite3_int64 ref_ids[5];
  float ref_dists[5];
  int ref_n = exact_ref_query(q, k, &b, allow, n_allow, ref_ids, ref_dists);
  mock_v3_exact_reset_counters();
  sqlite3_stmt *stmt = NULL;
  assert(sqlite3_prepare_v2(db, sql, -1, &stmt, NULL) == SQLITE_OK);
  int got_n = 0;
  while (sqlite3_step(stmt) == SQLITE_ROW) {
    assert(got_n < ref_n);
    assert(sqlite3_column_int64(stmt, 0) == ref_ids[got_n]);
    double got_d = sqlite3_column_double(stmt, 1);
    assert(fabs(got_d - (double)ref_dists[got_n]) < 1e-5);
    got_n++;
  }
  assert(got_n == ref_n);
  sqlite3_finalize(stmt);
  assert(g_mock_v3_exact.search_calls == expect_search);
  assert(g_mock_v3_exact.scan_calls == expect_scan);
}

static void test_storage_abi_v3_distance_eligibility(void) {
  printf("Starting %s...\n", __func__);
  sqlite3 *db = NULL;
  assert(sqlite3_open(":memory:", &db) == SQLITE_OK);
  assert(sqlite3_vec_init(db, NULL, NULL) == SQLITE_OK);
  assert(sqlite3_set_clientdata(db, SQLITE_VEC_STORAGE_KEY_PREFIX "mockv3exact",
                                (void *)&g_mock_v3_exact_methods, NULL) == SQLITE_OK);
  assert(sqlite3_exec(db, "CREATE VIRTUAL TABLE tv3d USING vec0(v float[2], storage=mockv3exact);",
                      NULL, NULL, NULL) == SQLITE_OK);

  // Issue #38 repro: query [0,1], row 1 [1,0], row 2 [0,1], k = 1 AND distance > 0.5 -> row 1.
  g_mock_v3_exact.n_rows = 2;
  g_mock_v3_exact.vecs[0][0] = 1.0f; g_mock_v3_exact.vecs[0][1] = 0.0f;
  g_mock_v3_exact.vecs[1][0] = 0.0f; g_mock_v3_exact.vecs[1][1] = 1.0f;
  float q_repro[2] = {0.0f, 1.0f};
  assert_query_matches_exact(
      db, "SELECT rowid, distance FROM tv3d WHERE v MATCH '[0,1]' AND k = 1 AND distance > 0.5",
      q_repro, 1, 1, 0.5f, 0, 0, 0, 0, 0, 0, NULL, -1, 0, 1);

  // 5-row fixture at exact L2 distances 0.0, 0.5, 1.0, 1.5, 2.0 from [0,0].
  g_mock_v3_exact.n_rows = 5;
  for (int i = 0; i < 5; i++) {
    g_mock_v3_exact.vecs[i][0] = 0.5f * (float)i;
    g_mock_v3_exact.vecs[i][1] = 0.0f;
  }
  float q0[2] = {0.0f, 0.0f};

  // Unconstrained and upper-bound-only queries stay on xSearch fast path.
  assert_query_matches_exact(
      db, "SELECT rowid, distance FROM tv3d WHERE v MATCH '[0,0]' AND k = 2",
      q0, 2, 0, 0, 0, 0, 0, 0, 0, 0, NULL, -1, 1, 0);
  assert_query_matches_exact(
      db, "SELECT rowid, distance FROM tv3d WHERE v MATCH '[0,0]' AND k = 3 AND distance < 1.0",
      q0, 3, 0, 0, 0, 0, 1, 1.0f, 0, 0, NULL, -1, 1, 0);
  assert_query_matches_exact(
      db, "SELECT rowid, distance FROM tv3d WHERE v MATCH '[0,0]' AND k = 3 AND distance <= 1.0",
      q0, 3, 0, 0, 0, 0, 0, 0, 1, 1.0f, NULL, -1, 1, 0);

  // Lower-bound predicates (> and >=) including cutoff equality fall back to xScan.
  assert_query_matches_exact(
      db, "SELECT rowid, distance FROM tv3d WHERE v MATCH '[0,0]' AND k = 1 AND distance > 0.5",
      q0, 1, 1, 0.5f, 0, 0, 0, 0, 0, 0, NULL, -1, 0, 1);
  assert_query_matches_exact(
      db, "SELECT rowid, distance FROM tv3d WHERE v MATCH '[0,0]' AND k = 2 AND distance >= 0.5",
      q0, 2, 0, 0, 1, 0.5f, 0, 0, 0, 0, NULL, -1, 0, 1);

  // Combined lower + upper bounds fall back to xScan.
  assert_query_matches_exact(
      db, "SELECT rowid, distance FROM tv3d WHERE v MATCH '[0,0]' AND k = 2 AND distance >= 0.5 AND distance <= 1.5",
      q0, 2, 0, 0, 1, 0.5f, 0, 0, 1, 1.5f, NULL, -1, 0, 1);
  assert_query_matches_exact(
      db, "SELECT rowid, distance FROM tv3d WHERE v MATCH '[0,0]' AND k = 2 AND distance > 0.5 AND distance < 1.5",
      q0, 2, 1, 0.5f, 0, 0, 1, 1.5f, 0, 0, NULL, -1, 0, 1);

  // Rowid allowlists combined with upper, lower, and combined bounds.
  sqlite3_int64 allow1[3] = {2, 3, 4};
  assert_query_matches_exact(
      db, "SELECT rowid, distance FROM tv3d WHERE v MATCH '[0,0]' AND k = 2 AND rowid IN (2, 3, 4) AND distance <= 1.0",
      q0, 2, 0, 0, 0, 0, 0, 0, 1, 1.0f, allow1, 3, 1, 0);
  sqlite3_int64 allow2[3] = {1, 3, 5};
  assert_query_matches_exact(
      db, "SELECT rowid, distance FROM tv3d WHERE v MATCH '[0,0]' AND k = 1 AND rowid IN (1, 3, 5) AND distance > 0.5",
      q0, 1, 1, 0.5f, 0, 0, 0, 0, 0, 0, allow2, 3, 0, 1);
  sqlite3_int64 allow3[4] = {1, 2, 3, 5};
  assert_query_matches_exact(
      db, "SELECT rowid, distance FROM tv3d WHERE v MATCH '[0,0]' AND k = 2 AND rowid IN (1, 2, 3, 5) AND distance >= 1.0 AND distance < 2.0",
      q0, 2, 0, 0, 1, 1.0f, 1, 2.0f, 0, 0, allow3, 4, 0, 1);

  assert(sqlite3_close(db) == SQLITE_OK);
  printf("  All storage ABI v3 distance eligibility tests passed.\n");
}

static void test_storage_abi_v3_lazy_prefetch(void) {
  printf("Starting %s...\n", __func__);
  sqlite3 *db = NULL;
  sqlite3_stmt *stmt = NULL;
  assert(sqlite3_open(":memory:", &db) == SQLITE_OK);
  assert(sqlite3_vec_init(db, NULL, NULL) == SQLITE_OK);
  assert(sqlite3_set_clientdata(db, SQLITE_VEC_STORAGE_KEY_PREFIX "mockv3exact",
                                (void *)&g_mock_v3_exact_methods, NULL) == SQLITE_OK);
  assert(sqlite3_exec(db, "CREATE VIRTUAL TABLE tv3p USING vec0(v float[2], +payload text, storage=mockv3exact);",
                      NULL, NULL, NULL) == SQLITE_OK);
  assert(sqlite3_exec(db,
                      "INSERT INTO tv3p(rowid, v, payload) VALUES "
                      "(1, '[0,0]', 'row-1'), "
                      "(2, '[1,0]', 'row-2'), "
                      "(3, '[2,0]', 'row-3');",
                      NULL, NULL, NULL) == SQLITE_OK);

  g_mock_v3_exact.n_rows = 3;
  g_mock_v3_exact.vecs[0][0] = 0.0f; g_mock_v3_exact.vecs[0][1] = 0.0f;
  g_mock_v3_exact.vecs[1][0] = 1.0f; g_mock_v3_exact.vecs[1][1] = 0.0f;
  g_mock_v3_exact.vecs[2][0] = 2.0f; g_mock_v3_exact.vecs[2][1] = 0.0f;
  g_mock_v3_exact.payloads[0] = "row-1";
  g_mock_v3_exact.payloads[1] = "row-2";
  g_mock_v3_exact.payloads[2] = "row-3";

  // 1. IDs-only query triggers zero prefetch and zero payload reads.
  mock_v3_exact_reset_counters();
  assert(sqlite3_prepare_v2(db, "SELECT rowid FROM tv3p WHERE v MATCH '[0,0]' AND k = 3",
                            -1, &stmt, NULL) == SQLITE_OK);
  for (int i = 1; i <= 3; i++) {
    assert(sqlite3_step(stmt) == SQLITE_ROW);
    assert(sqlite3_column_int64(stmt, 0) == i);
  }
  assert(sqlite3_step(stmt) == SQLITE_DONE);
  sqlite3_finalize(stmt);
  assert(g_mock_v3_exact.prefetch_calls == 0);
  assert(g_mock_v3_exact.prefetched_rows == 0);
  assert(g_mock_v3_exact.column_calls == 0);
  assert(g_mock_v3_exact.read_calls == 0);

  // 2. IDs-plus-distance query triggers zero prefetch and zero payload reads.
  mock_v3_exact_reset_counters();
  assert(sqlite3_prepare_v2(db, "SELECT rowid, distance FROM tv3p WHERE v MATCH '[0,0]' AND k = 3",
                            -1, &stmt, NULL) == SQLITE_OK);
  for (int i = 1; i <= 3; i++) {
    assert(sqlite3_step(stmt) == SQLITE_ROW);
    assert(sqlite3_column_int64(stmt, 0) == i);
  }
  assert(sqlite3_step(stmt) == SQLITE_DONE);
  sqlite3_finalize(stmt);
  assert(g_mock_v3_exact.prefetch_calls == 0);
  assert(g_mock_v3_exact.prefetched_rows == 0);
  assert(g_mock_v3_exact.column_calls == 0);
  assert(g_mock_v3_exact.read_calls == 0);

  // 3. Auxiliary payload query batches prefetch once on first payload read.
  mock_v3_exact_reset_counters();
  assert(sqlite3_prepare_v2(db, "SELECT rowid, payload FROM tv3p WHERE v MATCH '[0,0]' AND k = 3",
                            -1, &stmt, NULL) == SQLITE_OK);
  const char *expected[3] = {"row-1", "row-2", "row-3"};
  for (int i = 0; i < 3; i++) {
    assert(sqlite3_step(stmt) == SQLITE_ROW);
    assert(sqlite3_column_int64(stmt, 0) == i + 1);
    assert(strcmp((const char *)sqlite3_column_text(stmt, 1), expected[i]) == 0);
  }
  assert(sqlite3_step(stmt) == SQLITE_DONE);
  sqlite3_finalize(stmt);
  assert(g_mock_v3_exact.prefetch_calls == 1);
  assert(g_mock_v3_exact.prefetched_rows == 3);
  assert(g_mock_v3_exact.column_calls == 3);
  assert(g_mock_v3_exact.read_calls == 0);

  // 4. Vector + payload query shares a single batched prefetch.
  mock_v3_exact_reset_counters();
  assert(sqlite3_prepare_v2(db, "SELECT rowid, payload, v FROM tv3p WHERE v MATCH '[0,0]' AND k = 2",
                            -1, &stmt, NULL) == SQLITE_OK);
  for (int i = 0; i < 2; i++) {
    assert(sqlite3_step(stmt) == SQLITE_ROW);
    assert(sqlite3_column_int64(stmt, 0) == i + 1);
    assert(strcmp((const char *)sqlite3_column_text(stmt, 1), expected[i]) == 0);
    assert(sqlite3_column_bytes(stmt, 2) == (int)(2 * sizeof(float)));
  }
  assert(sqlite3_step(stmt) == SQLITE_DONE);
  sqlite3_finalize(stmt);
  assert(g_mock_v3_exact.prefetch_calls == 1);
  assert(g_mock_v3_exact.prefetched_rows == 2);
  assert(g_mock_v3_exact.column_calls == 2);
  assert(g_mock_v3_exact.read_calls == 2);

  // 5. Prefetch errors are skipped by IDs-only queries and propagated on payload queries.
  mock_v3_exact_reset_counters();
  g_mock_v3_exact.fail_prefetch_rc = SQLITE_IOERR;
  assert(sqlite3_prepare_v2(db, "SELECT rowid, distance FROM tv3p WHERE v MATCH '[0,0]' AND k = 2",
                            -1, &stmt, NULL) == SQLITE_OK);
  assert(sqlite3_step(stmt) == SQLITE_ROW);
  assert(sqlite3_step(stmt) == SQLITE_ROW);
  assert(sqlite3_step(stmt) == SQLITE_DONE);
  sqlite3_finalize(stmt);
  assert(g_mock_v3_exact.prefetch_calls == 0);

  assert(sqlite3_prepare_v2(db, "SELECT rowid, payload FROM tv3p WHERE v MATCH '[0,0]' AND k = 2",
                            -1, &stmt, NULL) == SQLITE_OK);
  assert(sqlite3_step(stmt) == SQLITE_IOERR);
  assert(strstr(sqlite3_errmsg(db), "mock prefetch io error") != NULL);
  sqlite3_finalize(stmt);
  assert(g_mock_v3_exact.prefetch_calls == 1);
  assert(g_mock_v3_exact.column_calls == 0);

  // 6. Real xColumn and xRead errors propagate after prefetch succeeds.
  mock_v3_exact_reset_counters();
  g_mock_v3_exact.fail_column_rc = SQLITE_IOERR;
  assert(sqlite3_prepare_v2(db, "SELECT rowid, payload FROM tv3p WHERE v MATCH '[0,0]' AND k = 2",
                            -1, &stmt, NULL) == SQLITE_OK);
  assert(sqlite3_step(stmt) != SQLITE_ROW);
  assert(strstr(sqlite3_errmsg(db), "mock column read error") != NULL);
  sqlite3_finalize(stmt);
  assert(g_mock_v3_exact.prefetch_calls == 1);
  assert(g_mock_v3_exact.column_calls == 1);

  mock_v3_exact_reset_counters();
  g_mock_v3_exact.fail_read_rc = SQLITE_IOERR;
  assert(sqlite3_prepare_v2(db, "SELECT rowid, v FROM tv3p WHERE v MATCH '[0,0]' AND k = 2",
                            -1, &stmt, NULL) == SQLITE_OK);
  assert(sqlite3_step(stmt) == SQLITE_IOERR);
  assert(strstr(sqlite3_errmsg(db), "mock vector read error") != NULL);
  sqlite3_finalize(stmt);
  assert(g_mock_v3_exact.prefetch_calls == 1);
  assert(g_mock_v3_exact.read_calls == 1);

  assert(sqlite3_close(db) == SQLITE_OK);
  printf("  All storage ABI v3 lazy prefetch tests passed.\n");
}

static void test_graph_bfs_streaming(void) {
  printf("Starting %s...\n", __func__);
  sqlite3 *db = NULL;
  sqlite3_stmt *stmtA = NULL, *stmtB = NULL;
  assert(sqlite3_open(":memory:", &db) == SQLITE_OK);
  assert(sqlite3_vec_init(db, NULL, NULL) == SQLITE_OK);

  // Build a 200-node tree/chain + cross-edges in table g0.
  assert(sqlite3_exec(db, "CREATE TABLE g0(src INTEGER, dst INTEGER);", NULL, NULL, NULL) == SQLITE_OK);
  assert(sqlite3_exec(db, "BEGIN;", NULL, NULL, NULL) == SQLITE_OK);
  sqlite3_stmt *ins = NULL;
  assert(sqlite3_prepare_v2(db, "INSERT INTO g0 VALUES (?, ?)", -1, &ins, NULL) == SQLITE_OK);
  for (int i = 1; i < 200; i++) {
    sqlite3_bind_int(ins, 1, i);
    sqlite3_bind_int(ins, 2, i + 1);
    assert(sqlite3_step(ins) == SQLITE_DONE);
    sqlite3_reset(ins);
    if (i + 2 <= 200) {
      sqlite3_bind_int(ins, 1, i);
      sqlite3_bind_int(ins, 2, i + 2);
      assert(sqlite3_step(ins) == SQLITE_DONE);
      sqlite3_reset(ins);
    }
  }
  sqlite3_finalize(ins);
  assert(sqlite3_exec(db, "COMMIT;", NULL, NULL, NULL) == SQLITE_OK);

  // Warm the CSR cache with a full scan.
  assert(sqlite3_prepare_v2(db, "SELECT count(*) FROM graph_bfs('g0','src','dst',1)", -1, &stmtA, NULL) == SQLITE_OK);
  assert(sqlite3_step(stmtA) == SQLITE_ROW);
  assert(sqlite3_column_int64(stmtA, 0) == 200);
  sqlite3_finalize(stmtA);
  i64 full_edges = g_graph_bfs_edges_scanned;
  assert(full_edges > 300);

  // 1. LIMIT 1 scans 0 edges.
  g_graph_bfs_edges_scanned = 0;
  assert(sqlite3_prepare_v2(db, "SELECT node, depth FROM graph_bfs('g0','src','dst',1) LIMIT 1", -1, &stmtA, NULL) == SQLITE_OK);
  assert(sqlite3_step(stmtA) == SQLITE_ROW);
  assert(sqlite3_column_int64(stmtA, 0) == 1);
  assert(sqlite3_column_int64(stmtA, 1) == 0);
  assert(sqlite3_step(stmtA) == SQLITE_DONE);
  sqlite3_finalize(stmtA);
  assert(g_graph_bfs_edges_scanned == 0);

  // 2. EXISTS stops early once target is reached.
  g_graph_bfs_edges_scanned = 0;
  assert(sqlite3_prepare_v2(db, "SELECT EXISTS(SELECT 1 FROM graph_bfs('g0','src','dst',1) WHERE node = 4)", -1, &stmtA, NULL) == SQLITE_OK);
  assert(sqlite3_step(stmtA) == SQLITE_ROW);
  assert(sqlite3_column_int64(stmtA, 0) == 1);
  sqlite3_finalize(stmtA);
  assert(g_graph_bfs_edges_scanned > 0 && g_graph_bfs_edges_scanned < 20);

  // 3. Interleaved cursors on the same cached GraphCsr do not interfere.
  assert(sqlite3_prepare_v2(db, "SELECT node, depth FROM graph_bfs('g0','src','dst',1,3)", -1, &stmtA, NULL) == SQLITE_OK);
  assert(sqlite3_prepare_v2(db, "SELECT node, depth FROM graph_bfs('g0','src','dst',10,3)", -1, &stmtB, NULL) == SQLITE_OK);
  i64 nodesA[16], depthsA[16], nodesB[16], depthsB[16];
  int nA = 0, nB = 0, doneA = 0, doneB = 0;
  while (!doneA || !doneB) {
    if (!doneA) {
      int rc = sqlite3_step(stmtA);
      if (rc == SQLITE_ROW) {
        nodesA[nA] = sqlite3_column_int64(stmtA, 0);
        depthsA[nA] = sqlite3_column_int64(stmtA, 1);
        nA++;
      } else {
        assert(rc == SQLITE_DONE);
        doneA = 1;
      }
    }
    if (!doneB) {
      int rc = sqlite3_step(stmtB);
      if (rc == SQLITE_ROW) {
        nodesB[nB] = sqlite3_column_int64(stmtB, 0);
        depthsB[nB] = sqlite3_column_int64(stmtB, 1);
        nB++;
      } else {
        assert(rc == SQLITE_DONE);
        doneB = 1;
      }
    }
  }
  sqlite3_finalize(stmtA);
  sqlite3_finalize(stmtB);
  assert(nA == 7 && nB == 7);
  assert(nodesA[0] == 1 && depthsA[0] == 0 && nodesA[6] == 7 && depthsA[6] == 3);
  assert(nodesB[0] == 10 && depthsB[0] == 0 && nodesB[6] == 16 && depthsB[6] == 3);

  // 4. Cache eviction while a streaming cursor is open preserves GraphCsr via refcount.
  assert(sqlite3_prepare_v2(db, "SELECT node, depth FROM graph_bfs('g0','src','dst',1,2)", -1, &stmtA, NULL) == SQLITE_OK);
  assert(sqlite3_step(stmtA) == SQLITE_ROW);
  assert(sqlite3_column_int64(stmtA, 0) == 1);
  for (int t = 1; t <= 10; t++) {
    char *sql = sqlite3_mprintf("CREATE TABLE g%d(src INTEGER, dst INTEGER); INSERT INTO g%d VALUES (1,2);", t, t);
    assert(sqlite3_exec(db, sql, NULL, NULL, NULL) == SQLITE_OK);
    sqlite3_free(sql);
    sql = sqlite3_mprintf("SELECT count(*) FROM graph_bfs('g%d','src','dst',1)", t);
    assert(sqlite3_prepare_v2(db, sql, -1, &stmtB, NULL) == SQLITE_OK);
    sqlite3_free(sql);
    assert(sqlite3_step(stmtB) == SQLITE_ROW);
    assert(sqlite3_column_int64(stmtB, 0) == 2);
    sqlite3_finalize(stmtB);
  }
  int rest = 0;
  while (sqlite3_step(stmtA) == SQLITE_ROW) rest++;
  assert(rest == 4); // nodes 2, 3 (depth 1) and 4, 5 (depth 2)
  sqlite3_finalize(stmtA);

  // 5. sqlite3_interrupt cancels an active streaming cursor cleanly.
  assert(sqlite3_prepare_v2(db, "SELECT node FROM graph_bfs('g0','src','dst',1)", -1, &stmtA, NULL) == SQLITE_OK);
  assert(sqlite3_step(stmtA) == SQLITE_ROW);
  sqlite3_interrupt(db);
  assert(sqlite3_step(stmtA) == SQLITE_INTERRUPT);
  sqlite3_finalize(stmtA);

  assert(sqlite3_close(db) == SQLITE_OK);
  printf("  All streaming graph_bfs tests passed.\n");
}

static void test_l2_cutoff_early_exit(void) {
  printf("Starting %s...\n", __func__);
  sqlite3 *db = NULL;
  sqlite3_stmt *stmt = NULL;
  assert(sqlite3_open(":memory:", &db) == SQLITE_OK);
  assert(sqlite3_vec_init(db, NULL, NULL) == SQLITE_OK);

  // 1. Multi-chunk table (2200 rows -> 3 chunks at default chunk_size=1024), dim=384.
  // Chunk 1 has k=5 close hits (d=1.0) and a tie at d=2.0; Chunk 2 has far rows (d=20.0)
  // that must be skipped, plus a lower-rowid/equal-distance tie at d=2.0.
  assert(sqlite3_exec(db, "CREATE VIRTUAL TABLE tl2 USING vec0(v float[384]);", NULL, NULL, NULL) == SQLITE_OK);
  assert(sqlite3_exec(db, "BEGIN;", NULL, NULL, NULL) == SQLITE_OK);
  assert(sqlite3_prepare_v2(db, "INSERT INTO tl2(rowid, v) VALUES (?, ?)", -1, &stmt, NULL) == SQLITE_OK);

  float buf[384];
  for (int row = 1; row <= 2200; row++) {
    memset(buf, 0, sizeof(buf));
    if (row <= 4) {
      buf[0] = 1.0f; // distance = 1.0
    } else if (row == 5 || row == 1500) {
      buf[0] = 2.0f; // cutoff tie at distance = 2.0
    } else {
      // Spread energy across all 384 dims so first 64 dims already exceed cutoff^2 = 4.0
      for (int d = 0; d < 384; d++) buf[d] = 1.0f;
    }
    sqlite3_bind_int64(stmt, 1, row);
    sqlite3_bind_blob(stmt, 2, buf, sizeof(buf), SQLITE_STATIC);
    assert(sqlite3_step(stmt) == SQLITE_DONE);
    sqlite3_reset(stmt);
  }
  sqlite3_finalize(stmt);
  assert(sqlite3_exec(db, "COMMIT;", NULL, NULL, NULL) == SQLITE_OK);

  memset(buf, 0, sizeof(buf)); // query = zero vector
#ifdef SQLITE_VEC_ENABLE_NEON
  g_l2_cutoff_vectors_skipped = 0;
  g_l2_cutoff_dims_skipped = 0;
#endif

  assert(sqlite3_prepare_v2(db, "SELECT rowid, distance FROM tl2 WHERE v MATCH ? AND k = 5", -1, &stmt, NULL) == SQLITE_OK);
  sqlite3_bind_blob(stmt, 1, buf, sizeof(buf), SQLITE_STATIC);
  sqlite3_int64 got_ids[5];
  double got_d[5];
  int n = 0;
  while (sqlite3_step(stmt) == SQLITE_ROW) {
    assert(n < 5);
    got_ids[n] = sqlite3_column_int64(stmt, 0);
    got_d[n] = sqlite3_column_double(stmt, 1);
    n++;
  }
  sqlite3_finalize(stmt);
  assert(n == 5);
  int seen14 = 0;
  for (int i = 0; i < 4; i++) {
    assert(got_ids[i] >= 1 && got_ids[i] <= 4);
    seen14 |= 1 << (int)(got_ids[i] - 1);
    assert(fabs(got_d[i] - 1.0) < 1e-6);
  }
  assert(seen14 == 0xF);
  // Row 5 / 1500 tie at distance 2.0 must be preserved.
  assert((got_ids[4] == 5 || got_ids[4] == 1500) && fabs(got_d[4] - 2.0) < 1e-6);
#ifdef SQLITE_VEC_ENABLE_NEON
  assert(g_l2_cutoff_vectors_skipped > 1000);
  assert(g_l2_cutoff_dims_skipped > 1000 * 320);
#endif

  // 2. Small dimension (dim=32 <= 64) does not trigger cutoff early-exit.
  assert(sqlite3_exec(db, "CREATE VIRTUAL TABLE tl2s USING vec0(v float[32]);", NULL, NULL, NULL) == SQLITE_OK);
  assert(sqlite3_exec(db, "INSERT INTO tl2s(rowid, v) VALUES (1, zeroblob(128)), (2, zeroblob(128));", NULL, NULL, NULL) == SQLITE_OK);
#ifdef SQLITE_VEC_ENABLE_NEON
  g_l2_cutoff_vectors_skipped = 0;
#endif
  assert(sqlite3_prepare_v2(db, "SELECT rowid FROM tl2s WHERE v MATCH zeroblob(128) AND k = 1", -1, &stmt, NULL) == SQLITE_OK);
  assert(sqlite3_step(stmt) == SQLITE_ROW);
  sqlite3_finalize(stmt);
#ifdef SQLITE_VEC_ENABLE_NEON
  assert(g_l2_cutoff_vectors_skipped == 0);
#endif

  assert(sqlite3_close(db) == SQLITE_OK);
  printf("  All L2 cutoff early-exit tests passed.\n");
}

static void test_knn_batch_shared_scan(void) {
  printf("Starting %s...\n", __func__);
  sqlite3 *db = NULL;
  sqlite3_stmt *stmt = NULL;
  assert(sqlite3_open(":memory:", &db) == SQLITE_OK);
  assert(sqlite3_vec_init(db, NULL, NULL) == SQLITE_OK);

  assert(sqlite3_exec(db, "CREATE VIRTUAL TABLE tb USING vec0(emb float[16], chunk_size=256);", NULL, NULL, NULL) == SQLITE_OK);
  assert(sqlite3_exec(db, "BEGIN;", NULL, NULL, NULL) == SQLITE_OK);
  assert(sqlite3_prepare_v2(db, "INSERT INTO tb(rowid, emb) VALUES (?, ?)", -1, &stmt, NULL) == SQLITE_OK);
  float v[16];
  for (int i = 1; i <= 800; i++) {
    for (int d = 0; d < 16; d++) v[d] = (float)((i * 7 + d * 13) % 1009) / 1009.0f;
    sqlite3_bind_int64(stmt, 1, i);
    sqlite3_bind_blob(stmt, 2, v, sizeof(v), SQLITE_STATIC);
    assert(sqlite3_step(stmt) == SQLITE_DONE);
    sqlite3_reset(stmt);
  }
  sqlite3_finalize(stmt);
  assert(sqlite3_exec(db, "DELETE FROM tb WHERE rowid IN (5, 100, 300);", NULL, NULL, NULL) == SQLITE_OK);
  assert(sqlite3_exec(db, "COMMIT;", NULL, NULL, NULL) == SQLITE_OK);

  // Build 8 packed queries.
  const int B = 8, K = 5;
  float queries[8][16];
  for (int q = 0; q < B; q++) {
    for (int d = 0; d < 16; d++) queries[q][d] = (float)((q * 11 + d * 3) % 50) / 50.0f;
  }

  // 1. Measure 8 repeated individual vec0 queries and record expected results.
  i64 exp_ids[8][5];
  double exp_dists[8][5];
  g_vec0_blob_bytes_read = 0;
  for (int q = 0; q < B; q++) {
    assert(sqlite3_prepare_v2(db, "SELECT rowid, distance FROM tb WHERE emb MATCH ? AND k = 5", -1, &stmt, NULL) == SQLITE_OK);
    sqlite3_bind_blob(stmt, 1, queries[q], sizeof(queries[q]), SQLITE_STATIC);
    int r = 0;
    while (sqlite3_step(stmt) == SQLITE_ROW) {
      assert(r < K);
      exp_ids[q][r] = sqlite3_column_int64(stmt, 0);
      exp_dists[q][r] = sqlite3_column_double(stmt, 1);
      r++;
    }
    assert(r == K);
    sqlite3_finalize(stmt);
  }
  i64 repeated_bytes = g_vec0_blob_bytes_read;

  // 2. Run 1 shared-scan vec_knn_batch call and verify parity + 8x fewer BLOB bytes.
  g_vec0_blob_bytes_read = 0;
  assert(sqlite3_prepare_v2(db, "SELECT query_idx, rowid, distance FROM vec_knn_batch('tb','emb',?,5)", -1, &stmt, NULL) == SQLITE_OK);
  sqlite3_bind_blob(stmt, 1, queries, sizeof(queries), SQLITE_STATIC);
  int total = 0;
  int step_rc;
  while ((step_rc = sqlite3_step(stmt)) == SQLITE_ROW) {
    int q = (int)sqlite3_column_int64(stmt, 0);
    i64 rowid = sqlite3_column_int64(stmt, 1);
    double d = sqlite3_column_double(stmt, 2);
    int r = total % K;
    assert(q == total / K);
    assert(rowid == exp_ids[q][r]);
    assert(fabs(d - exp_dists[q][r]) < 1e-6);
    total++;
  }
  if (step_rc != SQLITE_DONE) {
    fprintf(stderr, "batch step error (%d): %s\n", step_rc, sqlite3_errmsg(db));
  }
  assert(step_rc == SQLITE_DONE);
  assert(total == B * K);
  sqlite3_finalize(stmt);
  i64 batch_bytes = g_vec0_blob_bytes_read;
  assert(batch_bytes > 0 && batch_bytes * B == repeated_bytes);

  // 3. Shared allow_rowids eligibility filter matches repeated filtered queries.
  assert(sqlite3_prepare_v2(db, "SELECT query_idx, rowid FROM vec_knn_batch('tb','emb',?,2,'[10,20,30]')", -1, &stmt, NULL) == SQLITE_OK);
  sqlite3_bind_blob(stmt, 1, queries, sizeof(queries), SQLITE_STATIC);
  int cnt = 0;
  while (sqlite3_step(stmt) == SQLITE_ROW) {
    i64 rowid = sqlite3_column_int64(stmt, 1);
    assert(rowid == 10 || rowid == 20 || rowid == 30);
    cnt++;
  }
  assert(cnt == B * 2);
  sqlite3_finalize(stmt);

  // 4. Bounds enforcement: B > 64 or B * k > 8192 rejected.
  float big_q[65][16];
  memset(big_q, 0, sizeof(big_q));
  assert(sqlite3_prepare_v2(db, "SELECT * FROM vec_knn_batch('tb','emb',?,1)", -1, &stmt, NULL) == SQLITE_OK);
  sqlite3_bind_blob(stmt, 1, big_q, sizeof(big_q), SQLITE_STATIC);
  assert(sqlite3_step(stmt) == SQLITE_ERROR);
  sqlite3_finalize(stmt);

  assert(sqlite3_prepare_v2(db, "SELECT * FROM vec_knn_batch('tb','emb',?,513)", -1, &stmt, NULL) == SQLITE_OK);
  // 32 * 513 = 16416 > 8192
  float q32[32][16];
  memset(q32, 0, sizeof(q32));
  sqlite3_bind_blob(stmt, 1, q32, sizeof(q32), SQLITE_STATIC);
  assert(sqlite3_step(stmt) == SQLITE_ERROR);
  sqlite3_finalize(stmt);

  assert(sqlite3_close(db) == SQLITE_OK);
  printf("  All vec_knn_batch shared-scan tests passed.\n");
}

#if VEC_EXACT_ADAPTIVE
#include <fenv.h>
static void test_exact_rounding_guard(void) {
  int saved = fegetround();
  assert(fesetround(FE_TONEAREST) == 0);
  assert(exact_can_prune());
  assert(fesetround(FE_UPWARD) == 0);
  assert(!exact_can_prune());
  assert(fesetround(saved) == 0);
}
#endif

static void test_vec0_vector_chunk_shadow_names(void) {
  char name[32];
  for (int i = 0; i < VEC0_MAX_VECTOR_COLUMNS; i++) {
    sqlite3_snprintf(sizeof(name), name, "vector_chunks%02d", i);
    assert(vec0ShadowName(name) == 1);
  }
  sqlite3_snprintf(sizeof(name), name, "vector_chunks%02d", VEC0_MAX_VECTOR_COLUMNS);
  assert(vec0ShadowName(name) == 0);
  assert(vec0ShadowName("VECTOR_CHUNKS00") == 1);
  assert(vec0ShadowName("vector_chunks0") == 0);
  assert(vec0ShadowName("vector_chunks00_extra") == 0);
  assert(vec0ShadowName("vector_chunks0x") == 0);
}

int main() {
#if VEC_EXACT_ADAPTIVE
  test_exact_rounding_guard();
#endif
  printf("Starting unit tests...\n");
#ifdef SQLITE_VEC_ENABLE_AVX
  printf("SQLITE_VEC_ENABLE_AVX=1\n");
#endif
#ifdef SQLITE_VEC_ENABLE_NEON
  printf("SQLITE_VEC_ENABLE_NEON=1\n");
#endif
#if SQLITE_VEC_ENABLE_RESCORE
  printf("SQLITE_VEC_ENABLE_RESCORE=1\n");
#endif
#if !defined(SQLITE_VEC_ENABLE_AVX) && !defined(SQLITE_VEC_ENABLE_NEON)
  printf("SIMD: none\n");
#endif
  test_vec0_token_next();
  test_vec0_scanner();
  test_vec0_parse_vector_column();
  test_vec0_parse_partition_key_definition();
  test_distance_l2_sqr_float();
  test_distance_cosine_float();
  test_distance_hamming();
#if SQLITE_VEC_ENABLE_RESCORE
  test_rescore_quantize_float_to_bit();
  test_rescore_quantize_float_to_int8();
  test_rescore_quantized_byte_size();
  test_vec0_parse_vector_column_rescore();
#endif
#if SQLITE_VEC_EXPERIMENTAL_IVF_ENABLE
  test_ivf_quantize_int8();
  test_ivf_quantize_binary();
  test_ivf_config_parsing();
#endif
#if SQLITE_VEC_ENABLE_DISKANN
  test_vec0_parse_vector_column_diskann();
  test_diskann_validity_bitmap();
  test_diskann_neighbor_ids();
  test_diskann_quantize_binary();
  test_diskann_node_init_sizes();
  test_diskann_node_set_clear_neighbor();
  test_diskann_prune_select();
  test_diskann_quantized_vector_byte_size();
  test_diskann_config_defaults();
  test_diskann_quantize_int8();
  test_diskann_quantize_binary_16d();
  test_diskann_quantize_binary_all_positive();
  test_diskann_quantize_binary_all_negative();
  test_diskann_candidate_list_operations();
  test_diskann_visited_set_operations();
  test_diskann_visited_set_allocation_failure();
  test_diskann_prune_select_single_candidate();
  test_diskann_prune_select_all_identical_distances();
  test_diskann_prune_select_max_neighbors_1();
#endif
  test_vec0_fullscan_schema_rollback();
  test_graph_cache_module_lifetime();
  test_graph_witness_arena_boundaries();
  test_flat_selective_blob_reads();
  test_vec0_failed_drop_preserves_vtab();
  test_storage_abi_v3_search_and_stats();
  test_storage_abi_v3_distance_eligibility();
  test_storage_abi_v3_lazy_prefetch();
  test_graph_bfs_streaming();
  test_l2_cutoff_early_exit();
  test_knn_batch_shared_scan();
  test_vec0_vector_chunk_shadow_names();
  printf("All unit tests passed.\n");
}
