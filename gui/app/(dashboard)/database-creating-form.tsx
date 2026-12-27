'use client';

import { zodResolver } from '@hookform/resolvers/zod';
import { useRouter } from 'next/navigation';
import { useForm } from 'react-hook-form';
import { z } from 'zod';

import { CreateOptionField, TextFormField } from '@/components/form-fields';
import { toast } from '@/components/hooks/use-toast';
import { Form } from '@/components/ui/form';
import { CreateOption } from '@/lib/constant/common';
import { createDatabase } from './actions';

export const FormSchema = z.object({
  database_name: z
    .string({
      required_error: 'Please input name'
    })
    .trim(),
  create_option: z.nativeEnum(CreateOption)
});

interface IProps {
  hide(): void;
}

export function DatabaseCreatingForm({ hide }: IProps) {
  const router = useRouter();
  const form = useForm<z.infer<typeof FormSchema>>({
    resolver: zodResolver(FormSchema),
    defaultValues: {
      create_option: CreateOption.Error
    }
  });

  async function onSubmit(data: z.infer<typeof FormSchema>) {
    const ret = await createDatabase(data);
    console.log('🚀 ~ onSubmit ~ ret:', ret);
    if (ret.error_code === 0) {
      router.refresh();
      hide();
      toast({
        title: 'Create Success',
        description: ''
      });
    }
  }

  return (
    <Form {...form}>
      <form
        onSubmit={form.handleSubmit(onSubmit)}
        className="w-2/3 space-y-6"
        id="database-creating"
      >
        <TextFormField
          control={form.control}
          name="database_name"
          label="Database name"
          placeholder="name"
        />
        <CreateOptionField control={form.control} />
      </form>
    </Form>
  );
}
