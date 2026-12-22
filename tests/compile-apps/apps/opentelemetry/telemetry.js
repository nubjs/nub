const { NodeSDK } = require("@opentelemetry/sdk-node");
const { getNodeAutoInstrumentations } = require("@opentelemetry/auto-instrumentations-node");
const { InMemorySpanExporter, SimpleSpanProcessor } = require("@opentelemetry/sdk-trace");

const exporter = new InMemorySpanExporter();
const sdk = new NodeSDK({
  serviceName: "my-service",
  spanProcessors: [new SimpleSpanProcessor({ exporter })],
  instrumentations: [getNodeAutoInstrumentations()],
});
sdk.start();

module.exports = { exporter, sdk };
