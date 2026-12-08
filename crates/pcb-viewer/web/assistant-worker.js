// The assistant's Web Worker (SPEC 14.1): WebLLM's engine, driven by
// assistant.js through WebLLM's own worker protocol. Loading and
// generating happen here, so egui's frames never wait on the model.
import { WebWorkerMLCEngineHandler } from "https://esm.run/@mlc-ai/web-llm@0.2";

const handler = new WebWorkerMLCEngineHandler();
self.onmessage = (msg) => handler.onmessage(msg);
