import { InfoCard } from '@/components/info-card';
import { showConfigs, showVariables } from './actions';

export const dynamic = 'force-dynamic';
// import { getProducts } from '@/lib/db';

function KeyValue({ name, value }: { name: string; value: unknown }) {
  return (
    <p>
      {name}: {String(value)}
    </p>
  );
}

function EntriesCard({
  title,
  description,
  entries,
  omitErrorCode = false,
}: {
  title: string;
  description: string;
  entries: Record<string, unknown> | null | undefined;
  omitErrorCode?: boolean;
}) {
  return (
    <InfoCard title={title} description={description}>
      {Object.entries(entries ?? {})
        .filter(([key]) => !omitErrorCode || key !== 'error_code')
        .sort(([a], [b]) => a.localeCompare(b))
        .map(([key, value]) => (
          <KeyValue key={key} name={key} value={value} />
        ))}
    </InfoCard>
  );
}

export default async function ProductsPage() {
  const configs = await showConfigs();
  const variables = await showVariables();

  return (
    <div className="flex flex-col space-y-4">
      <InfoCard title="Briefs" description="Node briefs." />
      <EntriesCard
        title="Configures"
        description="System configures."
        entries={configs as Record<string, unknown> | null}
        omitErrorCode
      />
      <EntriesCard
        title="Variables"
        description="System global variables."
        entries={variables as Record<string, unknown> | null}
      />
    </div>
  );
}
