import Counter from './counter'

export const dynamic = 'force-dynamic'

export default function Page() {
  return (
    <main>
      <h1>Next.js release</h1>
      <p>Rendered on the server at request time.</p>
      <img src="/logo.svg" alt="logo" width="32" height="32" />
      <Counter />
    </main>
  )
}
