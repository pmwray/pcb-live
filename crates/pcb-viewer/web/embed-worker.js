// The embedding model's Web Worker (SPEC 14.8a): a small sentence model run
// with Transformers.js, for ranking datasheet sections by meaning. It is
// downloaded on first use (about 23 MB) and kept in the browser's cache.
//
// In: { id, texts }. Out: { id, vectors } (mean-pooled, normalised), or
// { id, error }.
import { pipeline } from "https://cdn.jsdelivr.net/npm/@huggingface/transformers@3";

const MODEL = "Xenova/all-MiniLM-L6-v2";
let extractor = null;

self.onmessage = async (e) => {
  const { id, texts } = e.data;
  try {
    if (!extractor) extractor = await pipeline("feature-extraction", MODEL, { dtype: "q8" });
    const vectors = [];
    for (let i = 0; i < texts.length; i += 8) {
      const out = await extractor(texts.slice(i, i + 8), { pooling: "mean", normalize: true });
      vectors.push(...out.tolist());
    }
    self.postMessage({ id, vectors });
  } catch (err) {
    self.postMessage({ id, error: String((err && err.message) || err) });
  }
};
