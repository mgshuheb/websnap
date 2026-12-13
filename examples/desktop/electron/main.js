'use strict'

// A minimal Electron app that serves its web content from a WebSnap release
// and follows a signed update channel. It loads the active release (or the
// content it shipped with), then checks for an update, which takes effect at
// the next start.
//
// Configuration comes from the environment:
//   WEBSNAP_CHANNEL      bucket (file://, s3://, ...) or descriptor URL
//   WEBSNAP_REFERENCE    reference name in the bucket (default: stable)
//   WEBSNAP_TRUSTED_KEY  ed25519:<hex> public key releases must be signed with
//   WEBSNAP_REPORT       optional: write what happened as JSON and quit
//   WEBSNAP_ROLLBACK=1   optional: activate the previous release instead

const path = require('node:path')
const fs = require('node:fs')
const { app, BrowserWindow, protocol, net } = require('electron')
const { createUpdater, createAssetHandler } = require('@websnap/electron')

protocol.registerSchemesAsPrivileged([{ scheme: 'app', privileges: { standard: true, secure: true } }])

const updater = createUpdater({
  source: process.env.WEBSNAP_CHANNEL,
  reference: process.env.WEBSNAP_REFERENCE || 'stable',
  root: path.join(app.getPath('userData'), 'updates'),
  trustedKeys: [process.env.WEBSNAP_TRUSTED_KEY],
})

async function main() {
  await app.whenReady()
  // Resolved once: this process keeps serving the release it started with.
  const dir = await updater.contentDir(path.join(__dirname, 'bundled'))
  protocol.handle('app', createAssetHandler({ dir: () => dir, net }))

  const win = new BrowserWindow({ show: false })
  await win.loadURL('app://content/')
  const shown = await win.webContents.executeJavaScript(
    "({ version: document.getElementById('version').textContent, script: document.body.dataset.script || null })",
  )

  const report = { dir, shown }
  try {
    if (process.env.WEBSNAP_ROLLBACK === '1') {
      report.rollback = await updater.rollback()
    } else {
      report.update = await updater.update()
    }
  } catch (err) {
    report.error = err.message
  }
  if (process.env.WEBSNAP_REPORT) {
    fs.writeFileSync(process.env.WEBSNAP_REPORT, JSON.stringify(report, null, 2))
    app.quit()
  } else {
    console.log(report)
    win.show()
  }
}

main().catch((err) => {
  console.error(err)
  app.exit(1)
})
