'use strict'

const http = require('node:http')
const ms = require('ms')

const started = Date.now()

const server = http.createServer((req, res) => {
  if (req.url === '/health') {
    res.writeHead(200, { 'content-type': 'application/json' })
    res.end(JSON.stringify({ status: 'ok', uptime: ms(Date.now() - started + 1000) }))
    return
  }
  if (req.url === '/api/time') {
    res.writeHead(200, { 'content-type': 'application/json' })
    res.end(JSON.stringify({ now: new Date().toISOString() }))
    return
  }
  res.writeHead(404).end()
})

server.listen(Number(process.env.PORT) || 3000, process.env.HOST || '127.0.0.1', () => {
  console.log(`listening on ${server.address().port}`)
})
