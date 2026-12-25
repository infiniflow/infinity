import { InfoCard } from '@/components/info-card';
import { showConfigs, showVariables } from './actions';

export const dynamic = 'force-dynamic';

function KeyValue({ name, value }: { name: string; value: unknown }) {
  return (
    <p>
      {name}: {String(value)}
    </p>
  );
}
// import { getProducts } from '@/lib/db';

export default async function ProductsPage() {
  const configs = await showConfigs();
  const variables = await showVariables();

  return (
    <div className="flex flex-col space-y-4">
      <InfoCard title="Briefs" description="Node briefs." />
      <InfoCard title="Configures" description="System configures.">
        {/* Render whatever the server actually returns: the previous list
            was hard-coded for the C++ build and the Rust server answers six
            of those keys, so most rows showed `undefined`. */}
        {Object.entries(configs ?? {})
          .filter(([key]) => key !== 'error_code')
          .sort(([a], [b]) => a.localeCompare(b))
          .map(([key, value]) => <KeyValue key={key} name={key} value={value} />)}
      </InfoCard>
      <InfoCard title="Variables" description="System global variables.">
        {Object.entries(variables ?? {})
          .sort(([a], [b]) => a.localeCompare(b))
          .map(([key, value]) => <KeyValue key={key} name={key} value={value} />)}
      </InfoCard>
    </div>
  );
}
