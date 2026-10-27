import { Construct } from 'constructs';
import * as cdk from 'aws-cdk-lib';
import * as lambda from 'aws-cdk-lib/aws-lambda';
import { NodejsFunction, OutputFormat } from 'aws-cdk-lib/aws-lambda-nodejs';
import * as sqs from 'aws-cdk-lib/aws-sqs';
import * as dynamodb from 'aws-cdk-lib/aws-dynamodb';
import * as iam from 'aws-cdk-lib/aws-iam';
import * as dsql from 'aws-cdk-lib/aws-dsql';
import * as cr from 'aws-cdk-lib/custom-resources';
import { RustFunction } from 'cargo-lambda-cdk';

import { SqsEventSource } from 'aws-cdk-lib/aws-lambda-event-sources';
import { ToolSetConfig } from './tools/tool-set';
import * as path from 'path';
import * as fs from 'fs';

/**
 * Locate the Cargo workspace that contains the `infinity-agent-lambda` crate.
 *
 * Inside the Infinity repository that workspace is the repo root. When this
 * library is installed as an npm package (e.g.
 * `pnpm add "github:hydro-project/infinity#path:agent"`), the `prepare`
 * script vendors the Rust workspace into `rust/` inside the package, so the
 * workspace is found there instead.
 *
 * The workspace root (rather than the crate directory) is what gets handed to
 * `cargo lambda build`, so path dependencies and the workspace-level
 * `Cargo.lock` resolve correctly, including under Docker bundling which only
 * mounts the manifest directory.
 */
function resolveAgentLambdaManifestPath(): string {
  const candidates = [
    // In-repo development: <repo>/crates/infinity-agent-lambda
    path.join(__dirname, '..', '..', '..'),
    // Installed package: <package>/rust/crates/infinity-agent-lambda
    path.join(__dirname, '..', '..', 'rust'),
  ];
  for (const candidate of candidates) {
    if (fs.existsSync(path.join(candidate, 'crates', 'infinity-agent-lambda', 'Cargo.toml'))) {
      return candidate;
    }
  }
  throw new Error(
    'Could not find the infinity-agent-lambda crate. Looked in:\n' +
      candidates.map((c) => `  - ${path.join(c, 'crates', 'infinity-agent-lambda')}`).join('\n') +
      '\nIf you installed this package from git, make sure the `prepare` script ran ' +
      '(it vendors the Rust workspace into the package); otherwise pass `codePath` explicitly.'
  );
}

/** Shared bundling defaults for all Node.js lambdas in this project. */
export const NODEJS_BUNDLING_DEFAULTS = {
  format: OutputFormat.ESM,
  externalModules: ['@aws-sdk/*', 'awslambda'],
  mainFields: ['module', 'main'],
};

export interface InfinityAgentsProps {
  /**
   * Path to the Lambda code
   */
  readonly codePath?: string;

  /**
   * Lambda function configuration
   */
  readonly lambdaProps?: Partial<lambda.FunctionProps>;
}

/**
 * The main InfinityAgent construct that manages the leader Lambda and tools
 */
export class InfinityAgent extends Construct {
  public readonly lambdaFunction: RustFunction;
  public readonly inputQueue: sqs.Queue;
  public readonly outputQueue: sqs.Queue;
  public readonly delayQueue: sqs.Queue;
  public readonly historyTable: dynamodb.Table;
  public readonly dsqlCluster: dsql.CfnCluster;
  public rapReceiverUrl: string;
  public readonly rapReceiverFunction: lambda.Function;
  private readonly schedulerRole: iam.Role;
  private readonly toolSetConfigs: ToolSetConfig[] = [];
  private toolsConfigResource?: cr.AwsCustomResource;

  constructor(scope: Construct, id: string, props: InfinityAgentsProps = {}) {
    super(scope, id);

    // DynamoDB table for per-thread state: session metadata, active subscriptions, and
    // pending user choices. Conversation history (including the dedup ids used to drop
    // redelivered inputs) lives in Aurora DSQL.
    this.historyTable = new dynamodb.Table(this, 'StateTable', {
      tableName: 'InfinityAgentsState',
      partitionKey: {
        name: 'session',
        type: dynamodb.AttributeType.STRING,
      },
      billingMode: dynamodb.BillingMode.PAY_PER_REQUEST,
      removalPolicy: cdk.RemovalPolicy.RETAIN,
      pointInTimeRecovery: true,
    });

    // Aurora DSQL cluster for conversation history
    this.dsqlCluster = new dsql.CfnCluster(this, 'ConversationHistoryCluster', {
      deletionProtectionEnabled: true,
    });

    // Dead Letter Queue for failed messages
    const deadLetterQueue = new sqs.Queue(this, 'DeadLetterQueue', {
      retentionPeriod: cdk.Duration.days(14),
      fifo: true,
    });

    // SQS FIFO Queue for incoming messages (agent input)
    // MessageGroupId = thread ID, so messages for different threads process concurrently
    this.inputQueue = new sqs.Queue(this, 'InputQueue', {
      fifo: true,
      contentBasedDeduplication: false,
      retentionPeriod: cdk.Duration.days(4),
      visibilityTimeout: cdk.Duration.minutes(15),
      deadLetterQueue: {
        queue: deadLetterQueue,
        maxReceiveCount: 3,
      },
    });

    // Dead Letter Queue for output messages
    const outputDeadLetterQueue = new sqs.Queue(this, 'OutputDeadLetterQueue', {
      retentionPeriod: cdk.Duration.days(14),
    });

    // SQS Standard Queue for agent outputs
    this.outputQueue = new sqs.Queue(this, 'OutputQueue', {
      retentionPeriod: cdk.Duration.days(4),
      deadLetterQueue: {
        queue: outputDeadLetterQueue,
        maxReceiveCount: 3,
      },
    });

    // IAM Role for EventBridge Scheduler to send messages to SQS
    this.schedulerRole = new iam.Role(this, 'SchedulerRole', {
      assumedBy: new iam.ServicePrincipal('scheduler.amazonaws.com'),
    });
    this.inputQueue.grantSendMessages(this.schedulerRole);

    // Standard SQS queue for short delays (supports per-message DelaySeconds up to 900s).
    // A relay Lambda forwards messages to the FIFO input queue after the delay expires.
    this.delayQueue = new sqs.Queue(this, 'DelayQueue', {
      retentionPeriod: cdk.Duration.days(4),
      visibilityTimeout: cdk.Duration.seconds(30),
    });

    const delayRelayFunction = new NodejsFunction(this, 'DelayRelayFunction', {
      entry: path.join(__dirname, 'delay-relay', 'index.mjs'),
      runtime: lambda.Runtime.NODEJS_24_X,
      handler: 'handler',
      bundling: NODEJS_BUNDLING_DEFAULTS,
      timeout: cdk.Duration.seconds(30),
      memorySize: 128,
      environment: {
        INPUT_QUEUE_URL: this.inputQueue.queueUrl,
      },
    });

    this.inputQueue.grantSendMessages(delayRelayFunction);

    delayRelayFunction.addEventSource(
      new SqsEventSource(this.delayQueue, {
        batchSize: 1,
        reportBatchItemFailures: true,
      })
    );

    // RAP (Reactive Agent Protocol) HTTP receiver Lambda.
    // Tool Lambdas POST their results here instead of sending directly to
    // SQS. Implemented in Rust (crates/infinity-agent-lambda, `rap-receiver`
    // binary) so callback conversion is shared with the rest of the runtime.
    const rapReceiverFunction = new RustFunction(this, 'RapReceiverFunction', {
      manifestPath: props.codePath || resolveAgentLambdaManifestPath(),
      binaryName: 'rap-receiver',
      architecture: lambda.Architecture.ARM_64,
      timeout: cdk.Duration.seconds(30),
      memorySize: 128,
      environment: {
        INPUT_QUEUE_URL: this.inputQueue.queueUrl,
      },
    });

    this.inputQueue.grantSendMessages(rapReceiverFunction);
    this.rapReceiverFunction = rapReceiverFunction;

    // Expose the receiver via a Function URL with IAM auth (SigV4)
    const rapReceiverUrl = rapReceiverFunction.addFunctionUrl({
      authType: lambda.FunctionUrlAuthType.AWS_IAM,
    });

    this.rapReceiverUrl = rapReceiverUrl.url;

    // Create the leader Lambda function using cargo-lambda-cdk
    this.lambdaFunction = new RustFunction(this, 'LeaderFunction', {
      manifestPath: props.codePath || resolveAgentLambdaManifestPath(),
      binaryName: 'infinity-agent-lambda',
      architecture: lambda.Architecture.ARM_64,
      timeout: cdk.Duration.minutes(15),
      memorySize: 128,
      recursiveLoop: lambda.RecursiveLoop.ALLOW,
      environment: {
        DYNAMODB_TABLE_NAME: this.historyTable.tableName,
        OUTPUT_QUEUE_URL: this.outputQueue.queueUrl,
        INPUT_QUEUE_URL: this.inputQueue.queueUrl,
        INPUT_QUEUE_ARN: this.inputQueue.queueArn,
        SCHEDULER_ROLE_ARN: this.schedulerRole.roleArn,
        DELAY_QUEUE_URL: this.delayQueue.queueUrl,
        DSQL_CLUSTER_ENDPOINT: this.dsqlCluster.attrEndpoint,
        RAP_CALLBACK_URL: this.rapReceiverUrl,
        RUST_BACKTRACE: '1',
      },
    });

    // Grant permissions
    this.historyTable.grantReadWriteData(this.lambdaFunction);
    this.outputQueue.grantSendMessages(this.lambdaFunction);
    this.inputQueue.grantSendMessages(this.lambdaFunction);
    this.delayQueue.grantSendMessages(this.lambdaFunction);

    // Grant Bedrock permissions
    this.lambdaFunction.addToRolePolicy(
      new iam.PolicyStatement({
        effect: iam.Effect.ALLOW,
        actions: ['bedrock:InvokeModel', 'bedrock:InvokeModelWithResponseStream'],
        resources: ['*'],
      })
    );

    // Grant DSQL permissions
    this.lambdaFunction.addToRolePolicy(
      new iam.PolicyStatement({
        effect: iam.Effect.ALLOW,
        actions: [
          'dsql:DbConnectAdmin',
          'dsql:GenerateDbConnectAuthToken',
        ],
        resources: [this.dsqlCluster.attrResourceArn],
      })
    );

    // Grant EventBridge Scheduler permissions
    this.lambdaFunction.addToRolePolicy(
      new iam.PolicyStatement({
        effect: iam.Effect.ALLOW,
        actions: ['scheduler:CreateSchedule', 'scheduler:DeleteSchedule'],
        resources: ['*'],
      })
    );

    // Grant permission to pass the scheduler role
    this.lambdaFunction.addToRolePolicy(
      new iam.PolicyStatement({
        effect: iam.Effect.ALLOW,
        actions: ['iam:PassRole'],
        resources: [this.schedulerRole.roleArn],
      })
    );

    // Add SQS as event source
    this.lambdaFunction.addEventSource(
      new SqsEventSource(this.inputQueue, {
        batchSize: 1,
        reportBatchItemFailures: true,
      })
    );
  }

  /**
   * Grant the leader Lambda permission to invoke a tool Lambda's Function URL (SigV4).
   */
  grantToolInvokeAccess(fn: lambda.IFunction): void {
    fn.grantInvokeUrl(this.lambdaFunction);
  }

  /**
   * Grant a Lambda function permission to invoke the RAP receiver Function URL (SigV4).
   */
  grantRapAccess(fn: lambda.IFunction): void {
    this.rapReceiverFunction.grantInvokeUrl(fn);
  }

  /**
   * Register a tool set configuration (called by tool sets during construction)
   * Stores config in a DynamoDB item via a custom resource at deploy time.
   * No size limits beyond DynamoDB's 400KB item limit.
   */
  registerToolSet(config: ToolSetConfig): void {
    this.toolSetConfigs.push(config);

    const toolsConfig = {
      tool_sets: this.toolSetConfigs,
    };

    const configKey = `__tools_config__`;

    // Remove previous custom resource if it exists, so we can recreate with updated config
    if (this.toolsConfigResource) {
      this.node.tryRemoveChild('ToolsConfigWriter');
    }

    this.toolsConfigResource = new cr.AwsCustomResource(this, 'ToolsConfigWriter', {
      onCreate: {
        service: 'DynamoDB',
        action: 'putItem',
        parameters: {
          TableName: this.historyTable.tableName,
          Item: {
            session: { S: configKey },
            config: { S: JSON.stringify(toolsConfig) },
          },
        },
        physicalResourceId: cr.PhysicalResourceId.of('tools-config'),
      },
      onUpdate: {
        service: 'DynamoDB',
        action: 'putItem',
        parameters: {
          TableName: this.historyTable.tableName,
          Item: {
            session: { S: configKey },
            config: { S: JSON.stringify(toolsConfig) },
          },
        },
        physicalResourceId: cr.PhysicalResourceId.of('tools-config'),
      },
      policy: cr.AwsCustomResourcePolicy.fromSdkCalls({
        resources: [this.historyTable.tableArn],
      }),
    });

    this.lambdaFunction.addEnvironment('TOOLS_CONFIG_DDB_KEY', configKey);
  }
}
