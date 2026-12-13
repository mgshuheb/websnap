export function loader() {
  return { rendered: 'on the server' }
}

export default function Home({ loaderData }: { loaderData: { rendered: string } }) {
  return (
    <main>
      <h1>WebSnap React Router example</h1>
      <p id="rendered">{`Rendered ${loaderData.rendered}`}</p>
    </main>
  )
}
