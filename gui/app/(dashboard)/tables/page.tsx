import SideMenu, { MenuItem } from '@/components/ui/side-menu';
import {
  Table,
  TableBody,
  TableCell,
  TableHead,
  TableHeader,
  TableRow
} from '@/components/ui/table';
import { listDatabase, listTable } from '../actions';
import { InfinityContextMenuContent } from './context-menu';

export const dynamic = 'force-dynamic';

/// `listTable` answers both shapes: `tables` is an array of
/// `{name, table_name}` objects, `table_names` a flat array of strings. Using
/// an object where a name is expected renders `[object Object]`.
function tableNamesOf(
  ret: { tables?: unknown; table_names?: unknown } | null | undefined
): string[] {
  const raw = ret?.tables ?? ret?.table_names ?? [];
  return (raw as Array<string | { name?: string; table_name?: string }>)
    .map((x) => (typeof x === 'string' ? x : (x.table_name ?? x.name ?? '')))
    .filter((x) => x.length > 0);
}

async function InfinityTable() {
  const tables = await listTable('default_db');
  const tableNames = tableNamesOf(tables);
  return (
    <Table>
      <TableHeader>
        <TableRow>
          <TableHead className="text-center">Name</TableHead>
        </TableRow>
      </TableHeader>
      <TableBody>
        {tableNames.map((table: string) => (
          <TableRow key={table}>
            <TableCell className="font-medium">{table}</TableCell>
          </TableRow>
        ))}
      </TableBody>
    </Table>
  );
}

export default async function DatabasePage() {
  const items: MenuItem[] = [
    {
      key: 'sub1',
      label: 'Navigation',
      children: [
        {
          key: 'g1',
          label: 'Item 1'
        },
        {
          key: 'g2',
          label: 'Item 2'
        }
      ]
    }
  ];

  const ret = await listDatabase();
  if (ret.databases?.length > 1) {
    const latestDatabase = ret.databases?.at(-1);
    const tables = await listTable(latestDatabase);
    console.log('🚀 ~ ret:', tables);
    items.push({
      key: latestDatabase,
      label: latestDatabase,
      children: tableNamesOf(tables).map((name) => ({
        key: name,
        label: name
      }))
    });
  }

  return (
    <div className="flex divide-x ">
      <section className="w-40">
        <SideMenu
          items={items}
          contextMenuContent={(key: string) => (
            <InfinityContextMenuContent
              databaseName={key}
            ></InfinityContextMenuContent>
          )}
        ></SideMenu>
      </section>
      <section className="flex-1 text-center">
        <InfinityTable></InfinityTable>
      </section>
    </div>
  );
}
