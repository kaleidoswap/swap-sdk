import assert from "node:assert/strict";
import test from "node:test";
import { normalizePartnerKey, readAttribution } from "../dist/partner-key.js";

const PARTNER_KEY = "kld_live_01KZZYB138E7C3HZX7Q1YBGAQG_s3cr3t";

test("the HTTP-only entry points accept the public partner key format", () => {
  assert.equal(normalizePartnerKey(`  ${PARTNER_KEY}\n`), PARTNER_KEY);
  for (const apiKey of [
    "",
    "other",
    "kld_unknown_id_value",
    "kld_test__value",
    "kld_live_id_",
    "kld_test_id_a b",
    PARTNER_KEY + "x".repeat(512),
  ]) {
    assert.throws(() => normalizePartnerKey(apiKey), /partner key/, apiKey);
  }
});

test("the maker's attribution is read as data, null when absent", () => {
  const read = (headers) => readAttribution(new Headers(headers));
  assert.equal(read({ "X-Kaleido-Attribution": "api_key" }), "api_key");
  assert.equal(read({ "X-Kaleido-Attribution": "none" }), "none");
  assert.equal(read({}), null);
});
