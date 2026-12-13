// The fixtures are generated from the Rust types (see ipc_contract_fixtures_are_current in src-tauri/src/lib.rs)
// and typed as the matching TypeScript interfaces, so this file only compiles while both sides agree.
import * as fixtures from './ipc-contract.fixtures';

describe('IPC contract with the Rust backend', () => {
  it('every Rust wire type matches its TypeScript interface', () => {
    expect(fixtures.caseSnapshot.entities[0].type).toBe('Domain');
    expect(fixtures.manifestEntry.optional_keys).toEqual(['B_KEY']);
    expect(fixtures.keyStatus.required).toBe(false);
    expect(Object.keys(fixtures).length).toBe(9);
  });
});
