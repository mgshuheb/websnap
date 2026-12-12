import { createRequire } from 'node:module'

const ws = createRequire(import.meta.url)('./index.js')

export const {
  pack,
  inspect,
  verify,
  restore,
  diff,
  exportBundle,
  importBundle,
  push,
  pull,
  rollback,
  tag,
  history,
  gc,
  version,
  WebSnapError,
  packArtifact,
  nodeAdapter,
} = ws
export default ws
