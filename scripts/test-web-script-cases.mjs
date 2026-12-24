// Shared assertions for Node CI and real-browser WASM regression.
function equal(actual, expected, message) {
  if (JSON.stringify(actual) !== JSON.stringify(expected)) {
    throw new Error(`${message}: expected ${JSON.stringify(expected)}, got ${JSON.stringify(actual)}`);
  }
}

export function runGuestCases(PlaySession, projects, onPass) {
  const position = session => JSON.parse(session.frame_json()).entities[0].transform.position;
  for (const mode of ["valid", "trap", "spin"]) {
    const session = new PlaySession(projects[mode]);
    try {
      equal(position(session), [0, 0, 0], `${mode}: initial position`);
      session.advance_frame(1 / 60);
      const diagnostics = JSON.parse(session.diagnostics());
      if (mode !== "valid") {
        equal(position(session), [0, 0, 0], `${mode}: trapped commands must not apply`);
        if (!diagnostics.some(d => d.severity === "error")) throw new Error(`${mode}: trap/fuel must be diagnosed`);
      } else {
        equal(position(session), [1, 0, 0], "first tick");
        session.advance_frame(1 / 60);
        equal(position(session), [2, 0, 0], "second tick");
        equal(diagnostics, [], "first tick diagnostics");
        equal(JSON.parse(session.diagnostics()), [], "second tick diagnostics");
      }
      onPass(mode);
    } finally {
      session.free();
    }
  }
}
