import {
  Card,
  CardContent,
  CardDescription,
  CardHeader,
  CardTitle
} from '@/components/ui/card';
import { showConfigs, showVariables } from './actions';

export const dynamic = 'force-dynamic';
// import { getProducts } from '@/lib/db';

export default async function ProductsPage() {
  const configs = await showConfigs();
  const variables = await showVariables();

  return (
    <div className="flex flex-col space-y-4">
      <Card>
        <CardHeader>
          <CardTitle>Briefs</CardTitle>
          <CardDescription>Node briefs.</CardDescription>
        </CardHeader>
      </Card>
      <Card>
        <CardHeader>
          <CardTitle>Configures</CardTitle>
          <CardDescription>System configures.</CardDescription>
        </CardHeader>
        <CardContent>
          {/* Render whatever the server actually returns: the previous list
              was hard-coded for the C++ build and the Rust server answers six
              of those keys, so most rows showed `undefined`. */}
          {Object.entries(configs ?? {})
            .filter(([key]) => key !== 'error_code')
            .sort(([a], [b]) => a.localeCompare(b))
            .map(([key, value]) => (
              <p key={key}>
                {key}: {String(value)}
              </p>
            ))}
        </CardContent>
      </Card>
      <Card>
        <CardHeader>
          <CardTitle>Variables</CardTitle>
          <CardDescription>System global variables.</CardDescription>
        </CardHeader>
        <CardContent>
          {Object.entries(variables ?? {})
            .sort(([a], [b]) => a.localeCompare(b))
            .map(([key, value]) => (
              <p key={key}>
                {key}: {String(value)}
              </p>
            ))}
        </CardContent>
      </Card>
    </div>
  );
}
