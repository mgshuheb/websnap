// In the single-page build (WEBSNAP_EXAMPLE_MODE=spa) this runs once, at build time.
export function loader() {
  return { rendered: process.env.WEBSNAP_EXAMPLE_MODE === 'spa' ? 'at build time' : 'on the server' }
}

export default function Home({ loaderData }: { loaderData: { rendered: string } }) {
  return (
    <main>
      <h1>WebSnap React Router example</h1>
      <p id="rendered">{`Rendered ${loaderData.rendered}`}</p>
    </main>
  )
}
