#!/usr/bin/env python3
"""Generate a synthetic terragrunt monorepo for benchmarking.

    scripts/gen-bench.py <target dir> [units]

The layout follows the common "live" structure: a root config that reads
account/region/environment files, shared per-service configs that every
unit includes and exposes, and units that depend on each other.

    <target>/
      terragrunt.hcl                 root config
      _envcommon/<service>.hcl       shared per-service config
      live/<account>/account.hcl
      live/<account>/<region>/region.hcl
      live/<account>/<region>/<env>/env.hcl
      live/<account>/<region>/<env>/<service>/terragrunt.hcl
"""
import os
import subprocess
import sys

target = sys.argv[1]
units = int(sys.argv[2]) if len(sys.argv) > 2 else 5000

ACCOUNTS = ["prod", "nonprod", "shared", "sandbox"]
REGIONS = ["us-east-1", "us-west-2", "eu-central-1", "eu-west-1", "ap-south-1"]
ENVS = ["blue", "green", "canary", "batch", "edge"]
per_env = max(2, units // (len(ACCOUNTS) * len(REGIONS) * len(ENVS)))
SERVICES = ["vpc"] + [f"svc{i:03d}" for i in range(1, per_env)]


def write(path, text):
    os.makedirs(os.path.dirname(path), exist_ok=True)
    with open(path, "w") as f:
        f.write(text)


write(
    os.path.join(target, "terragrunt.hcl"),
    """locals {
  account_vars = read_terragrunt_config(find_in_parent_folders("account.hcl"))
  region_vars  = read_terragrunt_config(find_in_parent_folders("region.hcl"))
  env_vars     = read_terragrunt_config(find_in_parent_folders("env.hcl"))

  account = local.account_vars.locals.account
  region  = local.region_vars.locals.region
  env     = local.env_vars.locals.env
  prefix  = "${local.account}-${local.region}-${local.env}"
  tags = merge(
    local.account_vars.locals.tags,
    { Region = local.region, Environment = local.env, Path = path_relative_to_include() },
  )
}

remote_state {
  backend = "s3"
  config = {
    bucket = "state-${local.account}"
    key    = "${path_relative_to_include()}/terraform.tfstate"
    region = local.region
  }
}

inputs = {
  prefix = local.prefix
  tags   = local.tags
}
""",
)

for svc in SERVICES:
    write(
        os.path.join(target, "_envcommon", f"{svc}.hcl"),
        f"""locals {{
  env_vars    = read_terragrunt_config(find_in_parent_folders("env.hcl"))
  region_vars = read_terragrunt_config(find_in_parent_folders("region.hcl"))
  name        = "{svc}-${{local.env_vars.locals.env}}"
  base_source = "git::git@github.com:example/modules.git//{svc}"
  settings = {{
    replicas = local.env_vars.locals.env == "canary" ? 1 : 3
    zones    = [for z in ["a", "b", "c"] : "${{local.region_vars.locals.region}}${{z}}"]
    labels   = {{ for k in ["team", "service"] : k => "${{k}}-{svc}" }}
  }}
}}

terraform {{
  source = "${{local.base_source}}?ref=v1.0.0"
}}

inputs = {{
  name     = local.name
  settings = local.settings
}}
""",
    )

count = 0
for account in ACCOUNTS:
    write(
        os.path.join(target, "live", account, "account.hcl"),
        f'locals {{\n  account = "{account}"\n  tags    = {{ Account = "{account}", ManagedBy = "terragrunt" }}\n}}\n',
    )
    for region in REGIONS:
        write(
            os.path.join(target, "live", account, region, "region.hcl"),
            f'locals {{\n  region = "{region}"\n}}\n',
        )
        for env in ENVS:
            base = os.path.join(target, "live", account, region, env)
            write(os.path.join(base, "env.hcl"), f'locals {{\n  env = "{env}"\n}}\n')
            for i, svc in enumerate(SERVICES):
                deps = ""
                if svc != "vpc":
                    deps = '\ndependency "vpc" {\n  config_path = "../vpc"\n\n  mock_outputs = {\n    vpc_id = "vpc-00000000"\n  }\n}\n'
                    if i > 2 and i % 3 == 0:
                        deps += f'\ndependency "upstream" {{\n  config_path = "../{SERVICES[i - 1]}"\n}}\n'
                write(
                    os.path.join(base, svc, "terragrunt.hcl"),
                    f"""include "root" {{
  path = find_in_parent_folders()
}}

include "envcommon" {{
  path   = "${{dirname(find_in_parent_folders())}}/_envcommon/{svc}.hcl"
  expose = true
}}

locals {{
  extra_atlantis_dependencies = [
    find_in_parent_folders("env.hcl"),
    find_in_parent_folders("region.hcl"),
    find_in_parent_folders("account.hcl"),
  ]
}}
{deps}
inputs = {{
  name = include.envcommon.locals.name
}}
""",
                )
                count += 1

subprocess.run(["git", "init", "-q", target], check=True)
print(f"generated {count} units in {target}")
