// An enum, which Node's own type stripping refuses, so the output proves Nub compiled it.
enum Answer {
  Yes = 42,
}
console.log(JSON.stringify({ ok: Answer.Yes === 42 }));
