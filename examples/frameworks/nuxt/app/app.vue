<script setup lang="ts">
// `nuxt generate` renders the page once, at build time.
const where = import.meta.prerender ? 'at build time' : import.meta.server ? 'on the server' : 'in the browser'
</script>

<template>
  <h1>WebSnap Nuxt example</h1>
  <p id="rendered">Rendered {{ where }}</p>
</template>
