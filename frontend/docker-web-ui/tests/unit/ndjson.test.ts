import assert from 'node:assert/strict';
import test from 'node:test';
import {
  MAX_NDJSON_LINE_LENGTH,
  consumeNdjsonLines,
} from '../../src/utils/ndjson.ts';

function identity(line: string): string {
  return line;
}

test('consumeNdjsonLines_multiple_newline_delimited_items_in_one_chunk_emits_each_item', () => {
  // GIVEN one chunk containing three newline-delimited items
  // WHEN the chunk is consumed
  const parsed = consumeNdjsonLines('', 'alpha\nbeta\ngamma\n', identity);

  // THEN every item is emitted and no remainder is kept
  assert.deepEqual(parsed.events, ['alpha', 'beta', 'gamma']);
  assert.equal(parsed.remainder, '');
});

test('consumeNdjsonLines_item_split_across_chunks_preserves_the_partial_remainder', () => {
  // GIVEN a first chunk ending in a partial item
  // WHEN the partial remainder is completed by a second chunk
  const first = consumeNdjsonLines('', 'alpha\nbe', identity);
  const second = consumeNdjsonLines(first.remainder, 'ta\n', identity);

  // THEN only the complete item is emitted from each chunk
  assert.deepEqual(first.events, ['alpha']);
  assert.equal(first.remainder, 'be');
  assert.deepEqual(second.events, ['beta']);
  assert.equal(second.remainder, '');
});

test('consumeNdjsonLines_crlf_delimiters_strip_carriage_returns', () => {
  // GIVEN a chunk using CRLF line endings
  // WHEN the chunk is consumed
  const parsed = consumeNdjsonLines('', 'one\r\ntwo\r\n', identity);

  // THEN the carriage returns are not part of the emitted items
  assert.deepEqual(parsed.events, ['one', 'two']);
  assert.equal(parsed.remainder, '');
});

test('consumeNdjsonLines_empty_lines_are_ignored', () => {
  // GIVEN a chunk with leading, interior, and trailing empty lines
  // WHEN the chunk is consumed
  const parsed = consumeNdjsonLines('', '\n\none\n\n\ntwo\n\n', identity);

  // THEN only non-empty items are emitted
  assert.deepEqual(parsed.events, ['one', 'two']);
  assert.equal(parsed.remainder, '');
});

test('consumeNdjsonLines_remainder_without_trailing_newline_is_returned_not_emitted', () => {
  // GIVEN a chunk whose final item has no terminating newline
  // WHEN the chunk is consumed
  const parsed = consumeNdjsonLines('', 'complete\npartial', identity);

  // THEN the complete item is emitted and the partial item is returned
  assert.deepEqual(parsed.events, ['complete']);
  assert.equal(parsed.remainder, 'partial');
});

test('consumeNdjsonLines_line_longer_than_limit_throws_a_clear_error', () => {
  // GIVEN a newline-terminated line larger than the maximum allowed length
  const oversized = `${'x'.repeat(MAX_NDJSON_LINE_LENGTH + 1)}\n`;

  // WHEN the chunk is consumed
  // THEN a clear length-limit error is raised
  assert.throws(
    () => consumeNdjsonLines('', oversized, identity),
    /An NDJSON line exceeded the maximum allowed length of 128 KiB\./,
  );
});
