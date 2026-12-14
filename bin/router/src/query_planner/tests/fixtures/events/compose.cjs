const { readFileSync, writeFileSync } = require('node:fs');
const { composeServices } = require('@apollo/composition');
const { parse } = require('graphql');

const result = composeServices(['events', 'main'].map(name => ({
  name,
  url: name === 'events' ? '' : 'http://main',
  typeDefs: parse(readFileSync(`${__dirname}/${name}.graphql`, 'utf8')),
})));
if (result.errors) throw new AggregateError(result.errors);
writeFileSync(`${__dirname}/supergraph.graphql`, result.supergraphSdl);
