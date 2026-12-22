const path = require("node:path");
const { newEnforcer } = require("casbin");

async function main() {
  const enforcer = await newEnforcer(path.join(__dirname, "model.conf"), path.join(__dirname, "policy.csv"));
  for (const request of [["alice", "/reports/1", "GET"], ["alice", "/reports/1", "DELETE"], ["bob", "/reports/1", "GET"], ["bob", "/public/a", "GET"]]) {
    console.log(...request, await enforcer.enforce(...request));
  }
  console.log(await enforcer.getRolesForUser("alice"));
}

main();
