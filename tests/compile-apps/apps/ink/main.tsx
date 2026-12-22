import { useEffect } from "react";
import { Box, Text, render, useApp } from "ink";

const rows = [
  { name: "lint", state: "ok" },
  { name: "typecheck", state: "ok" },
  { name: "test", state: "failed" },
];

function Report() {
  const { exit } = useApp();
  useEffect(() => {
    exit();
  }, [exit]);

  return (
    <Box borderStyle="round" flexDirection="column" paddingX={1} width={30}>
      {rows.map((row) => (
        <Box key={row.name} justifyContent="space-between">
          <Text bold>{row.name}</Text>
          <Text color={row.state === "ok" ? "green" : "red"}>{row.state}</Text>
        </Box>
      ))}
    </Box>
  );
}

const app = render(<Report />);
await app.waitUntilExit();
console.log("done");
