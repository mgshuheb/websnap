<script setup lang="ts">
const where = import.meta.server ? 'on the server' : 'in the browser'
</script>

<template>
  <h1>WebSnap Nuxt example</h1>
  <p id="rendered">Rendered {{ where }}</p>
</template>
