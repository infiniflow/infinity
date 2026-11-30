'use client';

import { zodResolver } from '@hookform/resolvers/zod';
import { useRouter } from 'next/navigation';
import { useForm } from 'react-hook-form';
import { z } from 'zod';

import { toast } from '@/components/hooks/use-toast';
import {
  Form,
  FormControl,
  FormField,
  FormItem,
  FormLabel,
  FormMessage
} from '@/components/ui/form';
import { Input } from '@/components/ui/input';
import {
  Select,
  SelectContent,
  SelectItem,
  SelectTrigger,
  SelectValue
} from '@/components/ui/select';
import { CreateOption } from '@/lib/constant/common';
import { createTable } from '../actions';

export const FormSchema = z.object({
  database_name: z
    .string({
      required_error: 'Please input database name'
    })
    .trim(),
  table_name: z
    .string({
      required_error: 'Please input table name'
    })
    .trim(),
  // A single `name:type` pair per line; the server takes the parsed list.
  fields: z.string().trim().min(1, { message: 'Please input at least one field' }),
  create_option: z.nativeEnum(CreateOption)
});

interface IProps {
  databaseName?: string;
  hide(): void;
}

export function TableCreatingForm({ databaseName, hide }: IProps) {
  const router = useRouter();
  const form = useForm<z.infer<typeof FormSchema>>({
    resolver: zodResolver(FormSchema),
    defaultValues: {
      database_name: databaseName ?? 'default_db',
      // The README's `create_table` example is one field per line:
      //   c1 int
      //   c2 varchar
      fields: 'c1 int',
      create_option: CreateOption.Error
    }
  });

  async function onSubmit(data: z.infer<typeof FormSchema>) {
    // One field per line. Splitting on commas as well broke a legal type such
    // as `vec vector,4,float` into three fields and rejected the form before a
    // request was ever sent.
    const fields = data.fields
      .split('\n')
      .map((line) => line.trim())
      .filter((line) => line.length > 0)
      .map((line) => {
        const [name, ...rest] = line.split(/\s+/);
        return { name, type: rest.join(' ') };
      });
    if (fields.some((f) => !f.name || !f.type)) {
      toast({
        title: 'Create Failed',
        description: 'Each line must be "<name> <type>", e.g. "c1 int".',
        variant: 'destructive'
      });
      return;
    }
    // This dialog says "Create Table" but called `createDatabase` — it made a
    // database with the table's name and no table at all.
    const ret = await createTable({
      database_name: data.database_name,
      table_name: data.table_name,
      fields,
      create_option: data.create_option
    });
    if (ret?.error_code === 0) {
      router.refresh();
      hide();
      toast({ title: 'Create Success', description: '' });
    } else {
      toast({
        title: 'Create Failed',
        description: ret?.error_msg ?? 'The server rejected the request.',
        variant: 'destructive'
      });
    }
  }

  return (
    <Form {...form}>
      <form
        onSubmit={form.handleSubmit(onSubmit, () =>
          toast({
            title: 'Create Failed',
            description: 'Please fill in every field.',
            variant: 'destructive'
          })
        )}
        className="w-2/3 space-y-6"
        id="table-creating"
      >
        <FormField
          control={form.control}
          name="database_name"
          render={({ field }) => (
            <FormItem>
              <FormLabel>Name</FormLabel>
              <FormControl>
                <Input placeholder="name" {...field} />
              </FormControl>
              <FormMessage />
            </FormItem>
          )}
        />
        <FormField
          control={form.control}
          name="table_name"
          render={({ field }) => (
            <FormItem>
              <FormLabel>Table name</FormLabel>
              <FormControl>
                <Input placeholder="table name" {...field} />
              </FormControl>
              <FormMessage />
            </FormItem>
          )}
        />
        <FormField
          control={form.control}
          name="fields"
          render={({ field }) => (
            <FormItem>
              <FormLabel>Fields (one "name type" per line)</FormLabel>
              <FormControl>
                <textarea
                  className="flex min-h-[80px] w-full rounded-md border border-input bg-background px-3 py-2 text-sm ring-offset-background placeholder:text-muted-foreground focus-visible:outline-none focus-visible:ring-2 focus-visible:ring-ring focus-visible:ring-offset-2"
                  placeholder={'c1 int\nc2 varchar'}
                  {...field}
                />
              </FormControl>
              <FormMessage />
            </FormItem>
          )}
        />
        <FormField
          control={form.control}
          name="create_option"
          render={({ field }) => (
            <FormItem>
              <FormLabel>Create option</FormLabel>
              <Select onValueChange={field.onChange} defaultValue={field.value}>
                <FormControl>
                  <SelectTrigger>
                    <SelectValue placeholder="Select a conflict type" />
                  </SelectTrigger>
                </FormControl>
                <SelectContent>
                  <SelectItem value="error">error</SelectItem>
                  <SelectItem value="ignore_if_exists">
                    ignore_if_exists
                  </SelectItem>
                </SelectContent>
              </Select>
              <FormMessage />
            </FormItem>
          )}
        />
      </form>
    </Form>
  );
}
