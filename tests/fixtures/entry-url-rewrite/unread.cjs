// Leaves what Nub's loader worker announces unread on its port, as in a run whose
// entry ends before Node delivers it.
const workers = require("node:worker_threads");
const { MessageChannel } = workers;

workers.MessageChannel = function () {
  const channel = new MessageChannel();
  const { port1 } = channel;
  const on = port1.on.bind(port1);
  port1.on = (event, listener) => (event === "message" ? port1 : on(event, listener));
  return channel;
};
