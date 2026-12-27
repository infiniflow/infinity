'use server';

import { ApiUrl } from '@/lib/constant/api';
import { CreateOption, DropOption } from '@/lib/constant/common';
import {
  ITableColumns,
  ITableIndex,
  ITableSegment
} from '@/lib/databse-interface';
import { drop, get, post } from '@/lib/request';
import { isResponseListExist } from '@/lib/utils';
import { unstable_rethrow } from 'next/navigation';

export const listDatabase = async () => {
  try {
    const x = await get(`${ApiUrl.databases}`);
    console.log('🚀 ~ x:', x);
    return x;
  } catch (error) {
    unstable_rethrow(error);
    return { databases: [] };
  }
};

export const createDatabase = async (params: {
  database_name: string;
  create_option: CreateOption;
}) => {
  try {
    const x = await post(`${ApiUrl.databases}/${params.database_name}`, {
      create_option: params.create_option
    });
    console.log('🚀 ~ x:', x);
    return x;
  } catch (error) {
    console.log('🚀 ~ error:', error);
  }
};

export const dropDatabase = async (params: {
  database_name: string;
  drop_option: DropOption;
}) => {
  try {
    const x = await drop(`${ApiUrl.databases}/${params.database_name}`, {
      drop_option: params.drop_option
    });
    console.log('🚀 ~ x:', x);
    return x;
  } catch (error) {
    console.log('🚀 ~ error:', error);
  }
};

//#region table

export const listTable = async (database_name: string) => {
  try {
    const x = await get(
      `${ApiUrl.databases}/${database_name}/${ApiUrl.tables}`
    );
    return x;
  } catch (error) {
    console.log('🚀 ~ error:', error);
  }
};

export const createTable = async ({
  database_name,
  table_name,
  create_option,
  fields
}: {
  database_name: string;
  table_name: string;
  fields: Array<{ name: string; type: string; default?: string }>;
  create_option: CreateOption;
}) => {
  try {
    const x = await post(
      `${ApiUrl.databases}/${database_name}/${ApiUrl.tables}/${table_name}`,
      {
        create_option,
        fields
      }
    );
    return x;
  } catch (error) {
    console.log('🚀 ~ error:', error);
  }
};

export const dropTable = async ({
  database_name,
  table_name,
  drop_option
}: {
  database_name: string;
  table_name: string;
  drop_option: DropOption;
}) => {
  try {
    const x = await drop(
      `${ApiUrl.databases}/${database_name}/${ApiUrl.tables}/${table_name}`,
      {
        drop_option
      }
    );
    return x;
  } catch (error) {
    console.log('🚀 ~ error:', error);
  }
};

export const showConfigs = async () => {
  try {
    const x = await get(`${ApiUrl.configs}`);
    return x;
  } catch (error) {
    console.log('🚀 ~ error:', error);
    unstable_rethrow(error);
    return {};
  }
};

export const showVariables = async () => {
  try {
    const x = await get(`${ApiUrl.variables}/global`);
    return x;
  } catch (error) {
    unstable_rethrow(error);
    console.log('🚀 ~ error:', error);
    return {};
  }
};

const fetchTableList = async <T,>(
  database_name: string,
  table_name: string,
  suffix: string,
  key: string,
  map: (item: unknown) => T = (item) => item as T
): Promise<T[]> => {
  try {
    const x = await get(
      `${ApiUrl.databases}/${database_name}/${ApiUrl.tables}/${table_name}/${suffix}`
    );
    if (isResponseListExist(x, key)) {
      return (x?.[key] ?? []).map(map);
    }
    return [];
  } catch (error: unknown) {
    console.log('🚀 ~ error:', error);
    return [];
  }
};

export const showTableColumns = async ({
  database_name,
  table_name
}: {
  database_name: string;
  table_name: string;
}): Promise<ITableColumns[]> =>
  fetchTableList(database_name, table_name, ApiUrl.columns, 'columns');

export const showTableIndexes = async ({
  database_name,
  table_name
}: {
  database_name: string;
  table_name: string;
}): Promise<ITableIndex[]> =>
  fetchTableList(
    database_name,
    table_name,
    ApiUrl.indexes,
    'indexes',
    // The server names the projected columns `index_column_names`.
    (index: unknown) => {
      const value = index as {
        index_name: string;
        index_type?: string;
        index_column_names?: string;
        columns?: string;
      };
      return {
        index_name: value.index_name,
        index_type: value.index_type ?? '-',
        columns: value.index_column_names ?? value.columns ?? '-'
      };
    }
  );

export const showTableSegments = async ({
  database_name,
  table_name
}: {
  database_name: string;
  table_name: string;
}): Promise<ITableSegment[]> =>
  fetchTableList(
    database_name,
    table_name,
    ApiUrl.segments,
    'segments',
    (segment: ITableSegment) => segment
  );
//#endregion
