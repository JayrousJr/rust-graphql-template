// Regenerates contract/schema.graphql from the NestJS template without
// starting it (no database or Redis needed).
//
// The Prisma client imports `.js` files, so compile the NestJS project first:
//
//   cd ../nestjs-graphql-template
//   npx tsc -p tsconfig.json --outDir /tmp/nest-out --incremental false --declaration false --sourceMap false
//   node -e 'const ts=require("typescript");const c=ts.readConfigFile("tsconfig.json",ts.sys.readFile).config;const p={};for(const[k,v]of Object.entries(c.compilerOptions.paths))p[k]=v.map(x=>x.replace(/\.ts$/,".js"));require("fs").writeFileSync("/tmp/nest-out/tsconfig.json",JSON.stringify({compilerOptions:{baseUrl:"./",paths:p}}))'
//   npx tsc --module commonjs --target es2022 --esModuleInterop --skipLibCheck --outDir /tmp/nest-run ../rust-graphql-template/contract/print-nest-schema.ts
//   TS_NODE_PROJECT=/tmp/nest-out/tsconfig.json NODE_PATH=$PWD/node_modules \
//     node -r tsconfig-paths/register /tmp/nest-run/print-nest-schema.js /tmp/nest-out/src ../rust-graphql-template/contract/schema.graphql
import 'reflect-metadata';
import { readdirSync, statSync, writeFileSync } from 'fs';
import { join } from 'path';
import { NestFactory } from '@nestjs/core';
import { GraphQLSchemaBuilderModule, GraphQLSchemaFactory } from '@nestjs/graphql';
import { lexicographicSortSchema, printSchema } from 'graphql';

const [compiledSrc, outFile] = process.argv.slice(2);
if (!compiledSrc || !outFile) {
  console.error('usage: print-nest-schema <compiled src dir> <output .graphql>');
  process.exit(1);
}

function resolverFiles(dir: string): string[] {
  return readdirSync(dir).flatMap((name) => {
    const path = join(dir, name);
    if (statSync(path).isDirectory()) return resolverFiles(path);
    return name.endsWith('.resolver.js') ? [path] : [];
  });
}

async function main() {
  const resolvers = resolverFiles(compiledSrc).flatMap((file) =>
    Object.values(require(file) as Record<string, unknown>).filter(
      (v): v is Function => typeof v === 'function' && v.name.endsWith('Resolver'),
    ),
  );

  const app = await NestFactory.create(GraphQLSchemaBuilderModule, { logger: false });
  await app.init();
  const schema = await app.get(GraphQLSchemaFactory).create(resolvers);
  writeFileSync(outFile, printSchema(lexicographicSortSchema(schema)) + '\n');
  console.log(`${resolvers.length} resolvers: ${resolvers.map((r) => r.name).join(', ')}`);
}

main().catch((err) => {
  console.error(err);
  process.exit(1);
});
