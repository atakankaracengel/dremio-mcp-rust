// Ported from dremio/dremio-mcp (https://github.com/dremio/dremio-mcp),
// Copyright 2025 Dremio Corporation, licensed under the Apache License, Version 2.0.
// Modified and re-implemented in Rust; see LICENSE and NOTICE.

// Tool descriptions ported verbatim from the Python original (tools/list output).

pub const DOC_RUNSQLQUERY: &str = "Run a SQL query on the Dremio cluster and return the results.\nEnsure that SQL keywords like 'day', 'month', 'count', 'table' etc are enclosed in double quotes.\nDML statements (INSERT, UPDATE, DELETE, etc.) may or may not be permitted depending on project configuration.\nIf a DML query is not allowed, this will return an error.\n\nResults are capped at a server-decided response size limit. If the query returns more\ndata than fits, this tool returns the first rows that fit with \"truncated\": true,\n\"total_rows\", \"returned_rows\", and a message. Treat such a result as partial: for answers\nover all rows, refine the query, for example by aggregating, filtering more aggressively,\nselecting fewer columns, or fetching the data in stages.\n\nArgs:\nquery: sql query\n";

pub const DOC_BUILDUSAGEREPORT: &str = "Build a usage report for the project grouped by engines for the past 7 days\n\nHint: This is useful to plot a visualization\n\nArgs:\n    by: grouping the usage by 'PROJECT' or 'ENGINE'\n";

pub const DOC_HINTS: &str = "Dremio cluster has few key diminsions that can be used to analyze and optimize the cluster.\nLooking at the number of jobs and its statistics and failure rates, and overall system usage\n";

pub const DOC_GETUSEFULSYSTEMTABLENAMES: &str = "Gets the names of system tables in the dremio cluster, useful for various analysis.\nUse Get Schema of Table tool to get the schema of the table";

pub const DOC_GETSCHEMAOFTABLE: &str = "Gets the schema of the given table.\n\nArgs:\n    table_name: The fully qualified table name. Accepts either:\n      - A dot-separated string: '\"source\".\"schema\".\"table\"'\n      - A list of path components: [\"source\", \"schema\", \"table\"]\n\nReturns:\n    A dictionary with information about the table. The field \"fields\" is a list of dictionaries\n    that give column names and types. Optionally :\"text\" field and \"tag\" filed can provide more\n    information about the table\n";

pub const DOC_GETTABLEORVIEWLINEAGE: &str = "Finds the lineage of a table or view in the Dremio cluster\n\nArgs:\n    table_name: name of the table or view, including the schema. Be sure to quote the table name if it contains special characters\n\nReturns:\n    A json representation with the lineage of the table or view: `entities` (id, name, path and\n    type of every upstream and downstream object) and `sourceEdges` / `datasetEdges` (pairs of\n    `upstream` and `downstream` with an `entityId`). Only ids, paths and types are returned, not columns; use\n    GetSchemaOfTable on an entity's path to get its columns and other details.\n";

pub const DOC_SEARCHTABLEANDVIEWS: &str = "Runs a semantic search on the Dremio cluster to find tables and views that match\nthe query.  This is not an exhaustive search; at most ``topN`` results are returned\n(defaults to the server-side ``dremio.search_topN`` setting, which defaults to 10).\n\nArgs:\n    query: The search query describing the data you are looking for.\n    topN: Maximum number of TABLE/VIEW results to return.  Defaults to the\n          server-side ``dremio.search_topN`` limit.  Cannot exceed that limit.\n\nReturns:\n    A dict with a \"results\" key containing\n    1. \"table_and_views\" key - that has a list of objects that describe the found\n    tables, views, and\n    Each TABLE/VIEW object has \"name\", \"type\", \"tags\", \"description\", \"schema\", and optionally\n    \"relationships\" keys - that tell how this table is related to others.\n    The schema is included so you can avoid a separate GetSchemaOfTable call.\n    2. (when semantic layer is enabled) \"metrics\" key with list of approved metrics\n    along with their definitions\n    3. \"note\" key with truncation notice if topN was more than server limit.\n\nYou *must* trust relationships and metrics if available and give it more\nweight when figuring out which tables/views/objectives you are looking for.\n";

pub const DOC_SEARCHMETRICS: &str = "Search for metrics in the Dremio semantic layer that match a natural-language query.\n\nRequires ``enable_semantic_layer`` to be configured.  Returns an empty result when\nthe feature is not enabled.\n\nArgs:\n    query: Natural-language description of the metrics you are looking for.\n\nReturns:\n    A dict with the metric search results from the Dremio semantic layer.\n";

pub const DOC_GETTABLERELATIONSHIPS: &str = "Retrieve relationship metadata for a table or view in the Dremio semantic layer.\n\nRequires ``enable_semantic_layer`` to be configured.\n\nArgs:\n    path: The fully-qualified path of the table or view as a list of name components,\n          e.g. ``[\"Samples\", \"my_schema\", \"my_table\"]``.\n\nReturns:\n    A dict describing the relationships of the specified table or view.\n";

pub const DOC_DISCOVERDYNAMICTOOLS: &str = "Discover additional tools available from the Dremio server.\nCall this tool to get a list of dynamically available tools with their\nnames, descriptions, and input schemas.";

pub const DOC_CALLDYNAMICTOOL: &str = "Invoke a dynamically discovered tool on the Dremio server.\n\nArgs:\n    tool_name: The name of the tool to invoke, as returned by DiscoverDynamicTools.\n    tool_arguments: The arguments to pass to the tool, either as a JSON string or a dict.\n";

pub const DOC_GETRELEVANTMETRICS: &str = "\nGet the names and descriptions of the relevant prometheus metrics for the Dremio cluster.\nA metric that shares the same value for label 'daas_dremio_com_coordinator_project_id'\nbelongs to the same project\n\nReturns: A dictionary with\n    - key: name of the metric\n    - value: description of the metric\n";

pub const DOC_GETMETRICSCHEMA: &str = "\nGiven the name of the metric, this will return all the labels you can expect to see\nfor that metric.\n\nArgs:\n  metric: The name of the metric\n\nReturns: A dictionary with\n    - key: name of the label\n    - value: a sample value of the label\n";

pub const DOC_RUNPROMQL: &str = "\nRuns a prometheus query, over the last 7 days and returns the results\n\nArgs:\n  promql_query: The PromQL query to run\n";

pub const DOC_GETDESCRIPTIONOFTABLEORSCHEMA: &str = "\nGiven one or more table names or schema names, this will return the description of the table or schema, if any exists\nas well as the description of any parent schemas\n\nArgs:\n  name: The name of the table or schema or a list of names of tables or schemas\n\nReturns: A dictionary with\n    - key: a part of the table or schema name's heirarchy\n    - value: a dictionary with the description and tags\n";
